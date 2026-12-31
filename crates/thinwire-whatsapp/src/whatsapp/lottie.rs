// SPDX-License-Identifier: AGPL-3.0-only
//! The picture of a Lottie sticker.
//!
//! A Lottie sticker of WhatsApp (`application/was`) is a zip file with a
//! vector animation as JSON. The app draws one picture for each sticker, so
//! this module draws one frame of the animation.
//!
//! The file comes from another person, and the renderer has no limit of its
//! own: a composition that holds itself, or a shape with a billion copies,
//! would stop the helper. So [`Budget`] reads the animation first, and an
//! animation that is too large keeps the "[sticker]" label.

use std::collections::HashMap;
use std::io::{Cursor, Read};

use base64::Engine as _;
use rasterlottie::{Animation, RasterFrame, RenderConfig, Renderer, Rgba8};
use serde_json::{Value, json};
use thinwire_protocol::photo_resize;

/// The MIME type of a Lottie sticker.
pub(super) const MIME: &str = "application/was";

/// The animation in the zip file.
const ANIMATION: &str = "animation/animation.json";

/// The largest animation, unpacked.
const JSON_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// The longest side of the picture, in pixels.
const SIDE: f32 = 512.0;

/// The largest canvas side that an animation can have.
const CANVAS_MAX: u32 = 8192;

/// The most shapes and layers that one frame draws, with each copy counted.
const DRAW_MAX: u64 = 20_000;

/// The most compositions inside each other.
const DEPTH_MAX: usize = 8;

/// The longest side of a picture inside an animation, in pixels.
const IMAGE_MAX_SIDE: u32 = 2048;

/// The image of a downloaded sticker that fits the pipe: one frame of a
/// Lottie sticker, else the picture of the image file.
pub(super) fn sticker_image(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.starts_with(b"PK\x03\x04") {
        draw(&animation_json(bytes)?)
    } else {
        photo_resize::sticker_from_bytes(bytes)
    }
}

/// The animation of the zip file.
fn animation_json(bytes: &[u8]) -> Option<String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
    let names: Vec<String> = archive
        .file_names()
        .filter_map(|name| Some(name.ok()?.into_owned()))
        .collect();
    let name = names
        .iter()
        .find(|name| *name == ANIMATION)
        .or_else(|| names.iter().find(|name| name.ends_with(".json")))?;
    let file = archive.by_name(name).ok()?;
    let mut json = String::new();
    let read = file
        .take(JSON_MAX_BYTES + 1)
        .read_to_string(&mut json)
        .ok()?;
    (read as u64 <= JSON_MAX_BYTES).then_some(json)
}

/// Draw the first frame as a PNG. Many animations start empty: then the
/// frame in the middle is the picture.
fn draw(json: &str) -> Option<Vec<u8>> {
    let mut json: Value = serde_json::from_str(json).ok()?;
    if !Budget::allows(&json) {
        return None;
    }
    simplify(&mut json);
    let animation = Animation::from_json_str(&json.to_string()).ok()?;
    let long = animation.width.max(animation.height);
    if !(1..=CANVAS_MAX).contains(&long) {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let config = RenderConfig::new(Rgba8::TRANSPARENT, SIDE / long as f32);
    let prepared = Renderer::default().prepare(&animation).ok()?;
    let first = animation.in_point;
    let middle = f32::midpoint(first, animation.out_point);
    let frame = [first, middle]
        .into_iter()
        .filter_map(|at| prepared.render_frame(at, config).ok())
        .find(|frame| {
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 0)
        })?;
    photo_resize::sticker_from_rgba(frame.width, frame.height, straight_alpha(frame))
}

/// Write what the renderer refuses in a form that it reads.
///
/// - An expression is a script on a value. The phone apps ignore it too, and
///   use the value.
/// - A position with its own X and Y says `true` in newer files. The renderer
///   reads `1`.
/// - A path with no point draws nothing.
/// - A solid layer is a rectangle with one color.
fn simplify(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(simplify),
        Value::Object(object) => {
            if object.contains_key("k") && object.get("x").is_some_and(Value::is_string) {
                object.remove("x");
            }
            if object.get("s") == Some(&Value::Bool(true)) {
                object.insert("s".into(), json!(1));
            }
            if let Some(Value::Array(shapes)) = object.get_mut("it") {
                shapes.retain(|shape| !is_empty_path(shape));
            }
            if let Some(shapes) = solid_shapes(object) {
                object.insert("ty".into(), json!(4));
                object.insert("shapes".into(), shapes);
            }
            object.values_mut().for_each(simplify);
        }
        _ => {}
    }
}

fn is_empty_path(shape: &Value) -> bool {
    shape.get("ty").and_then(Value::as_str) == Some("sh")
        && shape
            .pointer("/ks/k/v")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
}

/// The rectangle of a solid layer (type 1). `None` for any other object.
fn solid_shapes(layer: &serde_json::Map<String, Value>) -> Option<Value> {
    if layer.get("ty")?.as_u64()? != 1 {
        return None;
    }
    let (width, height) = (layer.get("sw")?.as_f64()?, layer.get("sh")?.as_f64()?);
    let color = layer.get("sc")?.as_str()?.strip_prefix('#')?;
    let color = u32::from_str_radix(color, 16).ok()?;
    let part = |shift: u32| f64::from(color >> shift & 0xFF) / 255.0;
    let middle = json!({"a": 0, "k": [width / 2.0, height / 2.0]});
    Some(json!([{"ty": "gr", "it": [
        {"ty": "rc", "p": middle, "s": {"a": 0, "k": [width, height]}, "r": {"a": 0, "k": 0}},
        {"ty": "fl", "c": {"a": 0, "k": [part(16), part(8), part(0), 1]}, "o": {"a": 0, "k": 100}},
        {"ty": "tr", "p": {"a": 0, "k": [0, 0]}},
    ]}]))
}

/// The renderer multiplies each color by its alpha. A PNG does not.
fn straight_alpha(frame: RasterFrame) -> Vec<u8> {
    let mut pixels = frame.pixels;
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha == 0 {
            continue;
        }
        for color in &mut pixel[..3] {
            let value = (u16::from(*color) * 255 + alpha / 2) / alpha;
            *color = u8::try_from(value).unwrap_or(u8::MAX);
        }
    }
    pixels
}

/// What one frame of an animation draws, counted before the render.
struct Budget<'a> {
    compositions: HashMap<&'a str, &'a [Value]>,
    drawn: u64,
}

impl<'a> Budget<'a> {
    fn allows(animation: &'a Value) -> bool {
        let assets = items(animation, "assets");
        let mut budget = Budget {
            compositions: assets
                .iter()
                .filter_map(|asset| {
                    let layers = asset.get("layers")?.as_array()?;
                    Some((asset.get("id")?.as_str()?, layers.as_slice()))
                })
                .collect(),
            drawn: 0,
        };
        assets.iter().all(small_image) && budget.layers(items(animation, "layers"), 0).is_some()
    }

    /// `None` when the frame draws more than [`DRAW_MAX`].
    fn draws(&mut self, count: u64) -> Option<()> {
        self.drawn = self.drawn.saturating_add(count);
        (self.drawn <= DRAW_MAX).then_some(())
    }

    fn layers(&mut self, layers: &'a [Value], depth: usize) -> Option<()> {
        if depth > DEPTH_MAX {
            return None;
        }
        for layer in layers {
            self.draws(1 + items(layer, "masksProperties").len() as u64)?;
            self.shapes(items(layer, "shapes"), 1)?;
            let inner = layer
                .get("refId")
                .and_then(Value::as_str)
                .and_then(|id| self.compositions.get(id).copied());
            if let Some(inner) = inner {
                self.layers(inner, depth + 1)?;
            }
        }
        Some(())
    }

    /// `copies` is how often the group of these shapes draws.
    fn shapes(&mut self, shapes: &'a [Value], copies: u64) -> Option<()> {
        let kind =
            |shape: &Value, name: &str| shape.get("ty").and_then(Value::as_str) == Some(name);
        let copies = shapes
            .iter()
            .filter(|shape| kind(shape, "rp"))
            .fold(copies, |copies, repeater| {
                copies.saturating_mul(largest(repeater.get("c")).max(1))
            });
        for shape in shapes {
            let points = if kind(shape, "sr") {
                largest(shape.get("pt"))
            } else {
                0
            };
            self.draws(copies.saturating_mul(points.saturating_add(1)))?;
            self.shapes(items(shape, "it"), copies)?;
        }
        Some(())
    }
}

/// The list `key` of a JSON object, or an empty one.
fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The largest count that an animated value can have in any frame.
///
/// The time of a key frame is no count. The timing curve is one: the renderer
/// does not keep it between the two values, so a curve that goes past them
/// gives a larger count than each key frame has.
fn largest(value: Option<&Value>) -> u64 {
    let Some(value) = value.and_then(|value| value.get("k")) else {
        return 0;
    };
    let mut counts = numbers(Some(value));
    let mut curve = Vec::new();
    for frame in value.as_array().into_iter().flatten() {
        counts.extend(["s", "e"].iter().flat_map(|key| numbers(frame.get(key))));
        curve.extend(
            ["i", "o"]
                .iter()
                .flat_map(|key| numbers(frame.get(key).and_then(|handle| handle.get("y")))),
        );
    }
    let high = counts.iter().copied().fold(0.0, f64::max);
    let low = counts.iter().copied().fold(high, f64::min);
    let past = curve
        .into_iter()
        .map(|y| (y - 1.0).max(-y))
        .fold(0.0, f64::max);
    let most = (high - low).mul_add(past, high);
    if most.is_nan() {
        return u64::MAX;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let most = most.ceil() as u64;
    most
}

/// A number, or the numbers of a list.
fn numbers(value: Option<&Value>) -> Vec<f64> {
    match value {
        Some(Value::Array(values)) => values.iter().filter_map(Value::as_f64).collect(),
        Some(value) => value.as_f64().into_iter().collect(),
        None => Vec::new(),
    }
}

/// `false` for a picture in the animation that is too large to decode.
fn small_image(asset: &Value) -> bool {
    let Some(data) = asset
        .get("p")
        .and_then(Value::as_str)
        .and_then(|url| url.strip_prefix("data:"))
    else {
        return true;
    };
    data.split_once(";base64,")
        .and_then(|(_, data)| {
            base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .ok()
        })
        .and_then(|bytes| photo_resize::image_size(&bytes))
        .is_some_and(|(width, height)| width.max(height) <= IMAGE_MAX_SIDE)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    /// A red circle on a canvas of 100 by 50. `shape` goes into its group,
    /// and `assets` and `layers` into the animation.
    fn circle(from: u32, shape: &str, assets: &str, layers: &str) -> String {
        format!(
            r#"{{"v":"5.7.6","fr":30,"ip":0,"op":60,"w":100,"h":50,"assets":[{assets}],"layers":[
            {{"ty":4,"ind":1,"ip":{from},"op":60,"st":0,"ks":{{}},"shapes":[{{"ty":"gr","it":[
            {{"ty":"el","p":{{"a":0,"k":[50,25]}},"s":{{"a":0,"k":[40,40]}}}},{shape}
            {{"ty":"fl","c":{{"a":0,"k":[1,0,0,1]}},"o":{{"a":0,"k":50}}}},
            {{"ty":"tr","p":{{"a":0,"k":[0,0]}}}}]}}]}}{layers}]}}"#
        )
    }

    fn sticker(name: &str, json: &str) -> Vec<u8> {
        let mut file = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        file.start_file("animation/animation.json.overridden_metadata", options)
            .expect("entry");
        file.write_all(b"{}").expect("write");
        file.start_file(name, options).expect("entry");
        file.write_all(json.as_bytes()).expect("write");
        file.finish().expect("zip").into_inner()
    }

    fn picture(json: &str) -> Option<image::RgbaImage> {
        let png = sticker_image(&sticker(ANIMATION, json))?;
        assert!(png.len() <= photo_resize::PHOTO_MAX_BYTES);
        Some(image::load_from_memory(&png).expect("a PNG").to_rgba8())
    }

    #[test]
    fn a_lottie_sticker_is_a_picture_with_its_own_shape() {
        let image = picture(&circle(0, "", "", "")).expect("a picture");
        assert_eq!(image.dimensions(), (512, 256));
        assert_eq!(image.get_pixel(0, 0)[3], 0, "the background stays clear");
        // Half transparent, and still the full red.
        let [red, green, blue, alpha] = image.get_pixel(256, 128).0;
        assert!(red > 250 && green < 5 && blue < 5, "{red} {green} {blue}");
        assert!((120..=135).contains(&alpha), "{alpha}");
    }

    #[test]
    fn an_animation_that_starts_empty_shows_its_middle() {
        let image = picture(&circle(20, "", "", "")).expect("a picture");
        assert!(image.get_pixel(256, 128)[3] > 0);
        assert!(picture(&circle(59, "", "", "")).is_none(), "never drawn");
    }

    /// The renderer refuses each of these as the file writes it.
    #[test]
    fn what_the_renderer_refuses_is_made_simple() {
        let red = |json: &str| {
            let image = picture(json).expect("a picture");
            let [red, _, _, alpha] = image.get_pixel(256, 128).0;
            assert!(red > 250 && alpha > 0);
        };
        let plain = circle(0, "", "", "");
        let script = plain.replace(
            r#""s":{"a":0,"k":[40,40]}"#,
            r#""s":{"a":0,"k":[40,40],"x":"var $bm_rt; $bm_rt = loopOut();"}"#,
        );
        assert_ne!(script, plain);
        red(&script);
        let split = plain.replace(
            r#""ks":{}"#,
            r#""ks":{"p":{"s":true,"x":{"a":0,"k":0},"y":{"a":0,"k":0}}}"#,
        );
        assert_ne!(split, plain);
        red(&split);
        let empty = r#"{"ty":"sh","ks":{"a":0,"k":{"i":[],"o":[],"v":[],"c":true}}},"#;
        red(&circle(0, empty, "", ""));

        // A blue layer under the red circle.
        let solid =
            r##",{"ty":1,"ind":2,"sw":100,"sh":50,"sc":"#0000ff","ip":0,"op":60,"st":0,"ks":{}}"##;
        let image = picture(&circle(0, "", "", solid)).expect("a picture");
        assert_eq!(image.get_pixel(2, 2).0, [0, 0, 255, 255]);
    }

    #[test]
    fn an_animation_with_another_name_draws_too() {
        let file = sticker("a/sticker.json", &circle(0, "", "", ""));
        assert!(sticker_image(&file).is_some());
    }

    /// Two repeaters with three copies each draw nine circles, also when their
    /// key frames are late in the animation.
    #[test]
    fn the_time_of_a_key_frame_is_no_count() {
        let count = r#"[{"t":0,"s":[1],"o":{"x":[0.3],"y":[0]},"i":{"x":[0.6],"y":[1]}},
            {"t":1200,"s":[3]}]"#;
        let repeater =
            format!(r#"{{"ty":"rp","c":{{"a":1,"k":{count}}},"o":{{"a":0,"k":0}},"tr":{{}}}},"#);
        assert!(picture(&circle(0, &repeater.repeat(2), "", "")).is_some());

        let value = |json: &str| largest(Some(&serde_json::from_str(json).unwrap()));
        assert_eq!(value(&format!(r#"{{"a":1,"k":{count}}}"#)), 3);
        assert_eq!(value(r#"{"a":0,"k":5}"#), 5);
        assert_eq!(value(r#"{"a":0,"k":[2.5]}"#), 3);
        assert_eq!(
            value(r#"{"k":[{"t":0,"s":[-1e308]},{"t":9,"s":[1e308]}]}"#),
            u64::MAX
        );
    }

    /// Each of these stops the renderer or fills the memory.
    #[test]
    fn a_hostile_animation_keeps_the_label() {
        let itself = r#"{"id":"a","layers":[{"ty":0,"refId":"a","ip":0,"op":60,"st":0,"ks":{}}]}"#;
        let open = r#",{"ty":0,"refId":"a","ip":0,"op":60,"st":0,"ks":{}}"#;
        assert!(picture(&circle(0, "", itself, open)).is_none());

        let copies = |count: &str| {
            format!(r#"{{"ty":"rp","c":{{"a":0,"k":{count}}},"o":{{"a":0,"k":0}},"tr":{{}}}},"#)
        };
        assert!(picture(&circle(0, &copies("3"), "", "")).is_some());
        assert!(picture(&circle(0, &copies("1e12"), "", "")).is_none());
        assert!(picture(&circle(0, &copies(r#"[{"t":0,"s":[1e12]}]"#), "", "")).is_none());

        // The curve goes far under 0, so the count goes far over 3.
        let falls = r#"[{"t":-60,"s":[3],"o":{"x":[0.3],"y":[-1e9]},"i":{"x":[0.6],"y":[-1e9]}},
            {"t":60,"s":[1]}]"#;
        assert!(picture(&circle(0, &copies(falls), "", "")).is_none());

        let star = r#"{"ty":"sr","pt":{"a":0,"k":1e12},"p":{"a":0,"k":[0,0]}},"#;
        assert!(picture(&circle(0, star, "", "")).is_none());

        let wide = circle(0, "", "", "").replace(r#""w":100"#, r#""w":100000"#);
        assert!(picture(&wide).is_none());

        let long = format!("{}{}", circle(0, "", "", ""), " ".repeat(5 << 20));
        assert!(picture(&long).is_none());
    }

    #[test]
    fn a_large_picture_inside_the_animation_is_refused() {
        let asset = |side: u32| {
            let mut png = Cursor::new(Vec::new());
            image::GrayImage::new(side, 1)
                .write_to(&mut png, image::ImageFormat::Png)
                .expect("png");
            let data = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
            serde_json::json!({"id": "i", "p": format!("data:image/png;base64,{data}")})
        };
        assert!(small_image(&asset(IMAGE_MAX_SIDE)));
        assert!(!small_image(&asset(IMAGE_MAX_SIDE + 1)));
        assert!(small_image(&serde_json::json!({"id": "a", "layers": []})));
    }

    #[test]
    fn a_file_that_is_no_sticker_gives_no_picture() {
        assert!(sticker_image(b"PK\x03\x04 broken").is_none());
        assert!(sticker_image(b"not a sticker").is_none());
        assert!(picture("not json").is_none());
        assert!(picture("{}").is_none());
    }
}
