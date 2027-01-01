use std::io::Cursor;
use std::path::Path;

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
#[path = "image_fidelity/live.rs"]
mod live;
use tau_proto::CborValue;

/// Expected half-open crop in oriented-source pixels.
#[derive(Clone, Copy)]
struct ExpectedRegion {
    /// Left coordinate.
    x: i64,
    /// Top coordinate.
    y: i64,
    /// Crop width.
    width: i64,
    /// Crop height.
    height: i64,
}

/// Expected prepared raster geometry and patch accounting.
struct ExpectedOutput {
    /// Prepared width.
    width: i64,
    /// Prepared height.
    height: i64,
    /// Rounded-up patch count.
    patches: i64,
}

/// Runs isolated real-model observations for overview triage and high/crop
/// fine-detail inspection without disclosing answer values in the prompts.
///
/// Hermetic CI skips this test. Future proposals to make overview the default
/// or recommend it generally must explicitly opt in and satisfy the fuller
/// matrix in `docs/read-image-fidelity-oracle.md`; this smoke test alone is
/// insufficient.
#[test]
fn read_image_live_fidelity_oracle() -> Result<(), Box<dyn std::error::Error>> {
    if !live::enabled()? {
        return Ok(());
    }
    let png = fidelity_fixture_png()?;

    let overview = run_case(
        "read_image_fidelity_overview",
        &png,
        "Call blob_export on fidelity.png exactly once, then pass its returned blob reference to view_image exactly once \
         with mode overview and no region. Report the \
         two large panel colors from left to right as exactly OVERVIEW=<LEFT>-<RIGHT>, replacing \
         the placeholders with uppercase color names and adding no other text.",
    )?;
    assert_transform(
        &overview,
        "overview",
        None,
        ExpectedOutput {
            width: 1024,
            height: 576,
            patches: 576,
        },
    );
    assert_eq!(overview.response.trim(), "OVERVIEW=RED-GREEN");

    let high = run_case(
        "read_image_fidelity_high",
        &png,
        "Call blob_export on fidelity.png exactly once, then pass its returned blob reference to view_image exactly once \
         with mode high and no region. Count the \
         narrow black vertical bars inside the white target card near the lower right. Answer \
         exactly HIGH=<COUNT>, replacing the placeholder with the integer and adding no other text.",
    )?;
    assert_transform(
        &high,
        "high",
        None,
        ExpectedOutput {
            width: 1920,
            height: 1080,
            patches: 2040,
        },
    );
    assert_eq!(high.response.trim(), "HIGH=5");

    let crop = run_case(
        "read_image_fidelity_crop",
        &png,
        "Call blob_export on fidelity.png exactly once, then pass its returned blob reference to view_image exactly once \
         with mode high and region \
         x=1450,y=750,width=200,height=120. Count the narrow black vertical bars in that crop. \
         Answer exactly CROP=<COUNT>, replacing the placeholder with the integer and adding no \
         other text.",
    )?;
    assert_transform(
        &crop,
        "high",
        Some(ExpectedRegion {
            x: 1450,
            y: 750,
            width: 200,
            height: 120,
        }),
        ExpectedOutput {
            width: 200,
            height: 120,
            patches: 28,
        },
    );
    assert_eq!(crop.response.trim(), "CROP=5");
    Ok(())
}

/// Creates one isolated provider turn with the same deterministic raster.
fn run_case(
    name: &str,
    png: &[u8],
    prompt: &str,
) -> Result<tau_harness::InteractionOutcome, Box<dyn std::error::Error>> {
    live::run(name, png, prompt)
}

/// Assert exact provider-requested arguments and byte-free terminal metadata.
fn assert_transform(
    outcome: &tau_harness::InteractionOutcome,
    mode: &str,
    requested_region: Option<ExpectedRegion>,
    output: ExpectedOutput,
) {
    let calls = outcome
        .tool_calls
        .iter()
        .filter(|call| call.name.as_str() == "view_image")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1, "expected one view_image call");
    assert!(map_text(&calls[0].arguments, "key").is_some());
    assert!(map_value(&calls[0].arguments, "path").is_none());
    assert_eq!(map_text(&calls[0].arguments, "mode"), Some(mode));
    match requested_region {
        Some(region) => assert!(region_matches(
            map_value(&calls[0].arguments, "region"),
            region
        )),
        None => assert!(map_value(&calls[0].arguments, "region").is_none()),
    }

    let results = outcome
        .tool_results
        .iter()
        .filter(|result| result.tool_name.as_str() == "view_image")
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1, "expected one view_image result");
    assert!(results[0].provider_content.is_empty());
    let image = results[0];
    assert_eq!(image.call_id, calls[0].call_id);
    let mut exports = outcome
        .tool_calls
        .iter()
        .filter(|call| call.name.as_str() == "blob_export");
    let call = exports.next().expect("export call");
    assert!(exports.next().is_none(), "expected exactly one export");
    assert_eq!(
        map_text(&call.arguments, "path").map(Path::new),
        Some(Path::new("fidelity.png"))
    );
    let export = outcome
        .tool_results
        .iter()
        .find(|result| result.tool_name.as_str() == "blob_export" && result.call_id == call.call_id)
        .expect("correlated export result");
    let key: tau_proto::BlobReference = map_value(&calls[0].arguments, "key")
        .expect("image key")
        .deserialized()
        .expect("blob reference");
    assert_eq!(
        map_text(&export.result, "blob"),
        Some(key.into_key().as_str())
    );
    let (width, height) = map_text(&image.result, "size")
        .and_then(|size| size.split_once('x'))
        .expect("delivered dimensions");
    let width = width.parse::<i64>().expect("width");
    let height = height.parse::<i64>().expect("height");
    assert_eq!((width, height), (output.width, output.height));
    let transformed = (width, height) != (1920, 1080);
    assert_eq!(
        map_text(&image.result, "source_size"),
        transformed.then_some("1920x1080")
    );
    assert_eq!(((width + 31) / 32) * ((height + 31) / 32), output.patches);
    if let Some(region) = requested_region {
        let Some(tau_proto::ToolUsePayload::Text { text }) =
            image.display.as_ref().and_then(|d| d.payload.as_ref())
        else {
            panic!("missing crop metadata")
        };
        assert!(text.lines().any(|line| line
            == format!(
                "Crop: {},{} {}x{}",
                region.x, region.y, region.width, region.height
            )));
    }
}

/// Check one exact half-open region object.
fn region_matches(value: Option<&CborValue>, region: ExpectedRegion) -> bool {
    value.is_some_and(|value| {
        map_int(value, "x") == Some(region.x)
            && map_int(value, "y") == Some(region.y)
            && map_int(value, "width") == Some(region.width)
            && map_int(value, "height") == Some(region.height)
    })
}

/// Read one text field from a CBOR map.
fn map_text<'a>(value: &'a CborValue, name: &str) -> Option<&'a str> {
    match map_value(value, name) {
        Some(CborValue::Text(value)) => Some(value),
        _ => None,
    }
}

/// Read one integer field from a CBOR map.
fn map_int(value: &CborValue, name: &str) -> Option<i64> {
    match map_value(value, name) {
        Some(CborValue::Integer(value)) => i128::from(*value).try_into().ok(),
        _ => None,
    }
}

/// Read one field from a CBOR map.
fn map_value<'a>(value: &'a CborValue, name: &str) -> Option<&'a CborValue> {
    let CborValue::Map(entries) = value else {
        return None;
    };
    entries.iter().find_map(|(key, value)| {
        matches!(key, CborValue::Text(key) if key == name).then_some(value)
    })
}

/// Builds a stable 1920x1080 UI-like raster with large layout signals and a
/// source-scale fine-detail target whose answer key is five bars.
fn fidelity_fixture_png() -> Result<Vec<u8>, image::ImageError> {
    let mut image = RgbImage::from_pixel(1920, 1080, Rgb([245, 245, 245]));
    fill(&mut image, 0, 0, 960, 700, Rgb([220, 40, 40]));
    fill(&mut image, 960, 0, 960, 700, Rgb([35, 180, 70]));
    fill(&mut image, 1450, 750, 200, 120, Rgb([255, 255, 255]));
    for bar in 0..5 {
        fill(&mut image, 1500 + bar * 12, 790, 4, 40, Rgb([0, 0, 0]));
    }
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image).write_to(&mut bytes, ImageFormat::Png)?;
    Ok(bytes.into_inner())
}

/// Paint one in-bounds rectangle into a deterministic RGB fixture.
fn fill(image: &mut RgbImage, x: u32, y: u32, width: u32, height: u32, color: Rgb<u8>) {
    for py in y..y + height {
        for px in x..x + width {
            image.put_pixel(px, py, color);
        }
    }
}
