use std::{cell::RefCell, rc::Rc};
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{window, HtmlCanvasElement, HtmlElement, HtmlImageElement};

/// Sampled cover size for the average: small enough to stay cheap,
/// large enough to represent the artwork.
const SAMPLE_SIZE: u32 = 32;
/// Lightness window of the accent on dark themes.
const DARK_LIGHTNESS: (f64, f64) = (0.55, 0.70);
/// Lightness window of the accent on light themes.
const LIGHT_LIGHTNESS: (f64, f64) = (0.30, 0.45);

/// The average of the usable pixels of one sampled cover. Fully
/// transparent pixels and extreme near-black or near-white pixels
/// stay out, so padding and letterboxing never rule the accent.
/// Returns none when no pixel is usable.
pub fn average_cover_color(pixels: &[(u8, u8, u8, u8)]) -> Option<(u8, u8, u8)> {
    let mut sums = (0u64, 0u64, 0u64);
    let mut count = 0u64;
    for &(r, g, b, a) in pixels {
        if a < 128 || (r <= 8 && g <= 8 && b <= 8) || (r >= 247 && g >= 247 && b >= 247) {
            continue;
        }
        sums.0 += u64::from(r);
        sums.1 += u64::from(g);
        sums.2 += u64::from(b);
        count += 1;
    }
    if count == 0 {
        return None;
    }
    let mean = |sum: u64| u8::try_from((sum + count / 2) / count).unwrap_or(255);
    Some((mean(sums.0), mean(sums.1), mean(sums.2)))
}

/// Clamps the HSL lightness of one color into the window of the
/// current theme, keeping hue and saturation. Dark themes take a
/// light accent, light themes a dark one, so text over the accent
/// stays readable in both.
pub fn clamp_accent_lightness(rgb: (u8, u8, u8), dark_theme: bool) -> (u8, u8, u8) {
    let (hue, saturation, lightness) = rgb_to_hsl(rgb);
    let (min, max) = if dark_theme { DARK_LIGHTNESS } else { LIGHT_LIGHTNESS };
    hsl_to_rgb(hue, saturation, lightness.clamp(min, max))
}

/// The CSS value written into `--music-accent`.
pub fn accent_css_value(rgb: (u8, u8, u8)) -> String { format!("rgb({}, {}, {})", rgb.0, rgb.1, rgb.2) }

fn rgb_to_hsl((r, g, b): (u8, u8, u8)) -> (f64, f64, f64) {
    let (r, g, b) = (f64::from(r) / 255.0, f64::from(g) / 255.0, f64::from(b) / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let lightness = f64::midpoint(max, min);
    if (max - min).abs() < f64::EPSILON {
        return (0.0, 0.0, lightness);
    }
    let delta = max - min;
    let saturation = if lightness > 0.5 { delta / (2.0 - max - min) } else { delta / (max + min) };
    let hue = if (max - r).abs() < f64::EPSILON {
        ((g - b) / delta).rem_euclid(6.0)
    } else if (max - g).abs() < f64::EPSILON {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    (hue * 60.0, saturation, lightness)
}

fn hsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> (u8, u8, u8) {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let sector = (hue / 60.0).floor();
    let x = chroma * (1.0 - (((hue / 60.0) % 2.0) - 1.0).abs());
    let offset = lightness - chroma / 2.0;
    let (r, g, b) = match sector as i32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let channel = |value: f64| u8::try_from(((value + offset).clamp(0.0, 1.0) * 255.0).round() as i64).unwrap_or(255);
    (channel(r), channel(g), channel(b))
}

/// One averaged cover color in RGB.
pub type AccentColor = (u8, u8, u8);
/// Callback answered with the sampled accent, or none on failure.
pub type AccentCallback = Rc<dyn Fn(Option<AccentColor>)>;

/// Whether the page background reads as a dark theme, from its
/// computed color luminance. Used to pick the lightness window.
pub fn page_is_dark() -> bool {
    let Some(win) = window() else { return true };
    let Some(body) = win.document().and_then(|doc| doc.body()) else { return true };
    let style = win.get_computed_style(&body).ok().flatten();
    let Some(background) = style.map(|style| style.get_property_value("background-color").unwrap_or_default()) else {
        return true;
    };
    relative_luminance(&background).is_some_and(|luminance| luminance < 0.5)
}

fn relative_luminance(css_color: &str) -> Option<f64> {
    let inner = css_color.strip_prefix("rgb(")?.strip_suffix(")")?;
    let mut channels = inner.split(',').filter_map(|part| part.trim().parse::<f64>().ok());
    let r = channels.next()? / 255.0;
    let g = channels.next()? / 255.0;
    let b = channels.next()? / 255.0;
    Some(0.2126 * r + 0.7152 * g + 0.0722 * b)
}

/// Loads a cover at the sample size, draws it into a small canvas,
/// and answers the clamped average color. Cover URLs are
/// same-origin, so the canvas stays readable; any failure answers
/// none and the theme accent shows instead.
pub fn load_accent_color(url: &str, dark_theme: bool, on_done: AccentCallback) {
    let Some(document) = window().and_then(|win| win.document()) else {
        on_done(None);
        return;
    };
    let Some(image) = document.create_element("img").ok().and_then(|el| el.dyn_into::<HtmlImageElement>().ok()) else {
        on_done(None);
        return;
    };
    image.set_cross_origin(Some("anonymous"));
    // The closures live in one holder the handlers clear as
    // they run: after load or error the image holds no handler
    // and the holder drops both closures instead of leaking
    // one pair per cover change.
    type LoadClosures = (Closure<dyn FnMut()>, Closure<dyn FnMut()>);
    let holder: Rc<RefCell<Option<LoadClosures>>> = Rc::new(RefCell::new(None));
    let on_done_load = on_done.clone();
    let load_image = image.clone();
    let holder_load = holder.clone();
    let onload = Closure::wrap(Box::new(move || {
        let color = sample_image_color(&load_image).map(|rgb| clamp_accent_lightness(rgb, dark_theme));
        load_image.set_onload(None);
        load_image.set_onerror(None);
        let _pending = holder_load.borrow_mut().take();
        on_done_load(color);
    }) as Box<dyn FnMut()>);
    let on_done_error = on_done.clone();
    let error_image = image.clone();
    let holder_error = holder.clone();
    let onerror = Closure::wrap(Box::new(move || {
        error_image.set_onload(None);
        error_image.set_onerror(None);
        let _pending = holder_error.borrow_mut().take();
        on_done_error(None);
    }) as Box<dyn FnMut()>);
    image.set_onload(Some(onload.as_ref().unchecked_ref()));
    image.set_onerror(Some(onerror.as_ref().unchecked_ref()));
    *holder.borrow_mut() = Some((onload, onerror));
    image.set_src(url);
}

fn sample_image_color(image: &HtmlImageElement) -> Option<(u8, u8, u8)> {
    let document = window()?.document()?;
    let canvas = document.create_element("canvas").ok()?.dyn_into::<HtmlCanvasElement>().ok()?;
    canvas.set_width(SAMPLE_SIZE);
    canvas.set_height(SAMPLE_SIZE);
    let context = canvas.get_context("2d").ok()??;
    let context = context.dyn_into::<web_sys::CanvasRenderingContext2d>().ok()?;
    let size = f64::from(SAMPLE_SIZE);
    context.draw_image_with_html_image_element_and_dw_and_dh(image, 0.0, 0.0, size, size).ok()?;
    let data = context.get_image_data(0.0, 0.0, size, size).ok()?;
    let raw = data.data().to_vec();
    let pixels: Vec<(u8, u8, u8, u8)> =
        raw.as_chunks::<4>().0.iter().map(|chunk| (chunk[0], chunk[1], chunk[2], chunk[3])).collect();
    average_cover_color(&pixels)
}

/// Writes the accent variable on one panel. Callers pass none to
/// clear it back to the theme fallback.
pub fn apply_accent(element: &HtmlElement, rgb: Option<(u8, u8, u8)>) {
    let style = element.style();
    match rgb {
        Some(rgb) => {
            let _ = style.set_property("--music-accent", &accent_css_value(rgb));
        }
        None => {
            let _ = style.remove_property("--music-accent");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn average_skips_transparent_and_extreme_pixels() {
        let pixels = [
            (255, 0, 0, 255),
            (0, 255, 0, 255),
            (0, 0, 255, 255),
            (0, 0, 0, 255),
            (255, 255, 255, 255),
            (10, 20, 30, 0),
        ];
        assert_eq!(average_cover_color(&pixels), Some((85, 85, 85)));
        assert_eq!(average_cover_color(&[(9, 9, 9, 255), (11, 21, 31, 255)]), Some((10, 15, 20)));
        assert_eq!(average_cover_color(&[]), None);
        assert_eq!(average_cover_color(&[(0, 0, 0, 255), (255, 255, 255, 255), (1, 2, 3, 100)]), None);
        assert_eq!(average_cover_color(&[(8, 8, 8, 255), (248, 248, 248, 255)]), None, "edge extremes stay out");
    }

    #[test]
    fn lightness_clamp_hits_the_exact_theme_windows() {
        assert_eq!(clamp_accent_lightness((255, 0, 0), true), (255, 26, 26), "dark theme lifts pure red to 55 percent");
        assert_eq!(clamp_accent_lightness((255, 0, 0), false), (230, 0, 0), "light theme drops pure red to 45 percent");
        assert_eq!(clamp_accent_lightness((40, 40, 40), true), (140, 140, 140), "dark gray lifts to the window floor");
        assert_eq!(
            clamp_accent_lightness((200, 200, 200), false),
            (115, 115, 115),
            "light gray drops to the window ceiling"
        );
        assert_eq!(clamp_accent_lightness((10, 100, 200), true), (36, 135, 244));
        assert_eq!(clamp_accent_lightness((10, 100, 200), false), (10, 100, 200), "inside the window stays unchanged");
        assert_eq!(accent_css_value((255, 26, 26)), "rgb(255, 26, 26)");
    }

    #[test]
    fn hue_wraps_into_the_positive_range_for_red_dominant_colors() {
        let (hue, _, _) = rgb_to_hsl((255, 0, 128));
        assert_eq!((hue * 100.0).round(), 32988.0, "red with blue above green wraps past 360, not below zero");
        assert_eq!(hsl_to_rgb(hue, 1.0, 0.5), (255, 0, 128), "the wrapped hue round-trips to the same color");
    }

    #[test]
    fn page_luminance_reads_plain_rgb_values() {
        assert_eq!(relative_luminance("rgb(0, 0, 0)"), Some(0.0));
        assert_eq!(relative_luminance("rgba(0, 0, 0, 0)"), None);
        assert!(relative_luminance("rgb(255, 255, 255)").is_some_and(|value| value > 0.99));
    }
}
