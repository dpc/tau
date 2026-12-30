//! Bounded local raster decoding for the `read_image` tool.

use std::io::Cursor;
use std::sync::{Condvar, Mutex, OnceLock};

use image::{
    DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader,
    imageops as path_image_imageops,
};
use tau_proto::{
    BlobKey, CborValue, ImageContent, ImageDetail, ImageMediaType, ToolResultContentPart,
    ToolUsePayload, ToolUseState, ToolUseStats, ToolUseStatus,
};

use crate::blob_image::{media_display, parse_blob_key};

pub(crate) const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum encoded prepared bytes, shared with the optional blob uploader.
pub(crate) const MAX_ENCODED_BYTES: usize = 8 * 1024 * 1024;
const MAX_SOURCE_SIDE: u32 = 8192;
const MAX_SOURCE_PIXELS: u64 = 16_777_216;
const MAX_WEBP_SOURCE_PIXELS: u64 = 4_194_304;
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HIGH_SIDE: u32 = 2048;
const MAX_HIGH_PATCHES: u64 = 2500;
const MAX_OVERVIEW_SIDE: u32 = 1024;
const MAX_OVERVIEW_PATCHES: u64 = 600;
const PATCH_SIDE: u64 = 32;
const MAX_CONCURRENT_DECODES: usize = 1;

static DECODE_PERMITS: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();

/// Named local image-preparation profile selected by the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ImageMode {
    /// Compatibility profile with the existing 2048-side/2,500-patch limits.
    High,
    /// Experimental coarse-inspection profile with tighter 1024/600 limits.
    Overview,
}

impl ImageMode {
    /// Parse the optional model-visible mode, preserving high as the default.
    fn from_arguments(arguments: &CborValue) -> Result<Self, String> {
        match optional_argument_text(arguments, "mode")?.as_deref() {
            None | Some("high") => Ok(Self::High),
            Some("overview") => Ok(Self::Overview),
            Some(_) => Err("argument `mode` must be `high` or `overview`".to_owned()),
        }
    }

    /// Maximum prepared side and patch count for this profile.
    fn bounds(self) -> (u32, u64) {
        match self {
            Self::High => (MAX_HIGH_SIDE, MAX_HIGH_PATCHES),
            Self::Overview => (MAX_OVERVIEW_SIDE, MAX_OVERVIEW_PATCHES),
        }
    }

    /// Calculate the compatible patch-bounded size without resampling pixels.
    fn dimensions(self, width: u32, height: u32) -> ImageDimensions {
        let (max_side, max_patches) = self.bounds();
        let side_scale = f64::from(max_side) / f64::from(width.max(height));
        let patches = patch_count(width, height);
        let patch_scale = (max_patches as f64 / patches as f64).sqrt();
        let scale = 1.0_f64.min(side_scale).min(patch_scale);
        let mut target = if scale < 1.0 {
            ImageDimensions {
                width: (f64::from(width) * scale).floor().max(1.0) as u32,
                height: (f64::from(height) * scale).floor().max(1.0) as u32,
            }
        } else {
            ImageDimensions { width, height }
        };
        // Rounded-up patches can still exceed the budget after proportional
        // scaling. Keep the existing one-pixel reductions in geometry only.
        while max_patches < patch_count(target.width, target.height) {
            target.width = target.width.saturating_sub(1).max(1);
            target.height = target.height.saturating_sub(1).max(1);
        }
        target
    }
}

/// One raster size used while calculating a bounded resize.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ImageDimensions {
    /// Raster width in pixels.
    width: u32,
    /// Raster height in pixels.
    height: u32,
}

/// Half-open crop rectangle in pixels of the EXIF-oriented source raster.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ImageRegion {
    /// Left edge in oriented-source pixels.
    x: u32,
    /// Top edge in oriented-source pixels.
    y: u32,
    /// Non-zero crop width in oriented-source pixels.
    width: u32,
    /// Non-zero crop height in oriented-source pixels.
    height: u32,
}

impl ImageRegion {
    /// Parse an optional strict region object from tool arguments.
    fn from_arguments(arguments: &CborValue) -> Result<Option<Self>, String> {
        let CborValue::Map(arguments) = arguments else {
            return Ok(None);
        };
        let Some(value) = arguments.iter().find_map(|(key, value)| {
            matches!(key, CborValue::Text(key) if key == "region").then_some(value)
        }) else {
            return Ok(None);
        };
        let CborValue::Map(entries) = value else {
            return Err("argument `region` must be an object".to_owned());
        };
        for (key, _) in entries {
            match key {
                CborValue::Text(key) if matches!(key.as_str(), "x" | "y" | "width" | "height") => {}
                CborValue::Text(key) => {
                    return Err(format!("argument `region` has unknown field `{key}`"));
                }
                _ => return Err("argument `region` field names must be strings".to_owned()),
            }
        }
        Ok(Some(Self {
            x: region_u32(entries, "x")?,
            y: region_u32(entries, "y")?,
            width: region_extent(entries, "width")?,
            height: region_extent(entries, "height")?,
        }))
    }

    /// Select the complete oriented source raster.
    fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    /// Validate this half-open extent against an oriented source raster.
    fn validate(self, width: u32, height: u32) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err("argument `region` width and height must be non-zero".to_owned());
        }
        let right = self
            .x
            .checked_add(self.width)
            .ok_or_else(|| "argument `region` horizontal extent overflows".to_owned())?;
        let bottom = self
            .y
            .checked_add(self.height)
            .ok_or_else(|| "argument `region` vertical extent overflows".to_owned())?;
        if width < right || height < bottom {
            return Err(format!(
                "argument `region` ({},{} {}x{}) is outside oriented source {}x{}",
                self.x, self.y, self.width, self.height, width, height
            ));
        }
        Ok(())
    }
}

/// Canonical image plus source-transform metadata safe for generic surfaces.
struct PreparedImage {
    /// Typed canonical content directed only to image-capable providers.
    content: ImageContent,
    /// Full raster width after EXIF orientation.
    oriented_width: u32,
    /// Full raster height after EXIF orientation.
    oriented_height: u32,
    /// Exact oriented-source selection prepared for output.
    region: ImageRegion,
}

/// RAII permit limiting aggregate decoded-image memory in this extension.
struct DecodePermit;

impl DecodePermit {
    /// Wait for one of the fixed decode-memory slots.
    fn acquire() -> Self {
        let (mutex, changed) =
            DECODE_PERMITS.get_or_init(|| (Mutex::new(MAX_CONCURRENT_DECODES), Condvar::new()));
        let available = mutex.lock().expect("image decode permit lock poisoned");
        let mut available = changed
            .wait_while(available, |available| *available == 0)
            .expect("image decode permit lock poisoned");
        *available -= 1;
        Self
    }
}

impl Drop for DecodePermit {
    fn drop(&mut self) {
        let (mutex, changed) =
            DECODE_PERMITS.get_or_init(|| (Mutex::new(MAX_CONCURRENT_DECODES), Condvar::new()));
        let mut available = mutex.lock().expect("image decode permit lock poisoned");
        *available += 1;
        changed.notify_one();
    }
}

/// Parsed immutable blob request for one image inspection.
pub(crate) struct ReadImageRequest {
    /// Canonical original-byte identity requested by the caller.
    pub(crate) key: BlobKey,
    /// Local image-preparation profile.
    mode: ImageMode,
    /// Optional crop in oriented-source coordinates.
    requested_region: Option<ImageRegion>,
}

impl ReadImageRequest {
    /// Parse the strict model-visible read-image arguments.
    pub(crate) fn from_arguments(arguments: &CborValue) -> Result<Self, String> {
        let key = parse_blob_key(arguments)?;
        Ok(Self {
            key,
            mode: ImageMode::from_arguments(arguments)?,
            requested_region: ImageRegion::from_arguments(arguments)?,
        })
    }

    /// Decode and normalize verified original bytes into one typed tool result.
    pub(crate) fn prepare(self, bytes: &[u8]) -> Result<ReadImageOutput, String> {
        if MAX_SOURCE_BYTES < bytes.len() {
            return Err(format!(
                "image source exceeds the {} byte inspection limit",
                MAX_SOURCE_BYTES
            ));
        }
        let mode = self.mode;
        let requested_region = self.requested_region;
        let _permit = DecodePermit::acquire();
        let prepared = prepare_image(bytes, mode, requested_region)?;
        let image = prepared.content;
        let byte_count = image.data.len();
        let mut metadata = vec![(
            CborValue::Text("size".to_owned()),
            CborValue::Text(format!("{}x{}", image.width, image.height)),
        )];
        // Cropping and resizing preserve the full oriented source coordinate
        // space.
        if (image.width, image.height) != (prepared.oriented_width, prepared.oriented_height) {
            metadata.push((
                CborValue::Text("source_size".to_owned()),
                CborValue::Text(format!(
                    "{}x{}",
                    prepared.oriented_width, prepared.oriented_height
                )),
            ));
        }
        let result = CborValue::Map(metadata);
        let mut details = Vec::new();
        if (image.width, image.height) != (prepared.oriented_width, prepared.oriented_height) {
            details.push(format!(
                "Source: {}x{}",
                prepared.oriented_width, prepared.oriented_height
            ));
        }
        if prepared.region != ImageRegion::full(prepared.oriented_width, prepared.oriented_height) {
            details.push(format!(
                "Crop: {},{} {}x{}",
                prepared.region.x, prepared.region.y, prepared.region.width, prepared.region.height
            ));
        }
        let mut display = ToolUseState {
            info_chips: vec![format!("{}x{}", image.width, image.height)],
            payload: (!details.is_empty()).then(|| ToolUsePayload::Text {
                text: details.join("\n"),
            }),
            ..media_display(Some(&self.key), ToolUseStatus::Success, "ok")
        };
        display.stats = ToolUseStats {
            bytes: Some(byte_count as u64),
            ..ToolUseStats::default()
        };
        Ok(ReadImageOutput {
            result,
            provider_content: vec![ToolResultContentPart::Image(image)],
            display,
        })
    }
}

/// Prepared result returned to the main extension loop.
pub(crate) struct ReadImageOutput {
    /// Safe structured result normalized to provider text.
    pub(crate) result: CborValue,
    /// Canonical typed image content for audited provider routes.
    pub(crate) provider_content: Vec<ToolResultContentPart>,
    /// Metadata-only UI presentation.
    pub(crate) display: ToolUseState,
}

fn optional_argument_text(arguments: &CborValue, key: &str) -> Result<Option<String>, String> {
    match arguments {
        CborValue::Map(entries) => entries
            .iter()
            .find_map(|(candidate, value)| {
                matches!(candidate, CborValue::Text(candidate) if candidate == key).then(|| {
                    match value {
                        CborValue::Text(value) => Ok(Some(value.clone())),
                        _ => Err(format!("argument `{key}` must be a string")),
                    }
                })
            })
            .unwrap_or(Ok(None)),
        _ => Ok(None),
    }
}

fn prepare_image(
    bytes: &[u8],
    mode: ImageMode,
    requested_region: Option<ImageRegion>,
) -> Result<PreparedImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes));
    reader = reader
        .with_guessed_format()
        .map_err(|error| format!("cannot inspect image format: {error}"))?;
    let source_format = reader
        .format()
        .and_then(supported_format)
        .ok_or_else(|| "unsupported image format; expected PNG, JPEG, or WebP".to_owned())?;
    reject_animation(bytes, source_format)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| format!("cannot decode image header: {error}"))?;
    let (source_width, source_height) = decoder.dimensions();
    validate_source_dimensions(source_width, source_height, source_format)?;
    let decoded_bytes = decoder.total_bytes();
    validate_decoded_allocation(source_format, decoded_bytes)?;
    let orientation = decoder
        .orientation()
        .map_err(|error| format!("cannot inspect image orientation: {error}"))?;
    let mut decoded = DynamicImage::from_decoder(decoder)
        .map_err(|error| format!("cannot decode image: {error}"))?;
    decoded.apply_orientation(orientation);
    let (oriented_width, oriented_height) = decoded.dimensions();
    let region =
        requested_region.unwrap_or_else(|| ImageRegion::full(oriented_width, oriented_height));
    region.validate(oriented_width, oriented_height)?;
    if region != ImageRegion::full(oriented_width, oriented_height) {
        decoded = decoded.crop_imm(region.x, region.y, region.width, region.height);
    }
    decoded = resize_for_mode(decoded, mode);
    let (width, height) = decoded.dimensions();

    let (media_type, data) = encode_prepared_image(&decoded)?;
    if MAX_ENCODED_BYTES < data.len() {
        return Err(format!(
            "normalized image exceeds {MAX_ENCODED_BYTES} byte limit"
        ));
    }
    Ok(PreparedImage {
        content: ImageContent {
            media_type,
            data: data.into(),
            width,
            height,
            // Overview is a local transform, not provider `low` detail.
            detail: ImageDetail::High,
        },
        oriented_width,
        oriented_height,
        region,
    })
}

/// Compress the prepared raster without changing its dimensions.
fn encode_prepared_image(decoded: &DynamicImage) -> Result<(ImageMediaType, Vec<u8>), String> {
    if matches!(
        decoded.color(),
        image::ColorType::L16
            | image::ColorType::La16
            | image::ColorType::Rgb16
            | image::ColorType::Rgba16
    ) {
        // WebP would discard the low bits of each 16-bit sample.
        let mut data = Cursor::new(Vec::new());
        decoded
            .write_to(&mut data, ImageFormat::Png)
            .map_err(|error| format!("cannot normalize 16-bit image: {error}"))?;
        return Ok((ImageMediaType::Png, data.into_inner()));
    }

    let (width, height) = decoded.dimensions();
    // Borrow RGB(A) when available; only grayscale needs expansion.
    let expanded;
    let encoder = match decoded {
        DynamicImage::ImageRgb8(rgb) => webp::Encoder::from_rgb(rgb, width, height),
        DynamicImage::ImageRgba8(rgba) => webp::Encoder::from_rgba(rgba, width, height),
        _ => {
            expanded = decoded.to_rgba8();
            webp::Encoder::from_rgba(&expanded, width, height)
        }
    };
    let mut config = webp::WebPConfig::new()
        .map_err(|()| "cannot initialize WebP encoder configuration".to_owned())?;
    config.method = 6;
    config.quality = 80.0;
    config.lossless = 1;
    config.exact = 1; // Preserve RGB even where alpha is zero.
    let lossless = encoder.encode_advanced(&config);

    config.lossless = 0;
    config.exact = 0;
    let lossy = encoder.encode_advanced(&config);

    // Prefer exact pixels on ties. A failed candidate can't win, but the
    // other candidate is still usable.
    let best = match (lossless, lossy) {
        (Ok(lossless), Ok(lossy)) if lossy.len() < lossless.len() => lossy,
        (Ok(lossless), _) => lossless,
        (Err(_), Ok(lossy)) => lossy,
        (Err(lossless), Err(lossy)) => {
            return Err(format!(
                "cannot normalize WebP image: lossless {lossless:?}, lossy {lossy:?}"
            ));
        }
    };
    Ok((ImageMediaType::Webp, best.to_vec()))
}

fn region_extent(entries: &[(CborValue, CborValue)], name: &str) -> Result<u32, String> {
    let value = region_u32(entries, name)?;
    if value == 0 {
        return Err(format!("argument `region.{name}` must be non-zero"));
    }
    Ok(value)
}

fn region_u32(entries: &[(CborValue, CborValue)], name: &str) -> Result<u32, String> {
    let value = entries
        .iter()
        .find_map(|(key, value)| {
            matches!(key, CborValue::Text(key) if key == name).then_some(value)
        })
        .ok_or_else(|| format!("argument `region.{name}` is required"))?;
    let CborValue::Integer(value) = value else {
        return Err(format!("argument `region.{name}` must be an integer"));
    };
    let value = u32::try_from(i128::from(*value))
        .map_err(|_| format!("argument `region.{name}` must fit in an unsigned 32-bit integer"))?;
    Ok(value)
}

fn validate_decoded_allocation(
    media_type: ImageMediaType,
    decoded_bytes: u64,
) -> Result<(), String> {
    let decoded_byte_limit = if media_type == ImageMediaType::Webp {
        MAX_DECODE_ALLOC_BYTES / 2
    } else {
        MAX_DECODE_ALLOC_BYTES
    };
    if decoded_byte_limit < decoded_bytes {
        Err(format!(
            "decoded image requires {decoded_bytes} bytes; limit is {decoded_byte_limit}"
        ))
    } else {
        Ok(())
    }
}

fn supported_format(format: ImageFormat) -> Option<ImageMediaType> {
    match format {
        ImageFormat::Png => Some(ImageMediaType::Png),
        ImageFormat::Jpeg => Some(ImageMediaType::Jpeg),
        ImageFormat::WebP => Some(ImageMediaType::Webp),
        _ => None,
    }
}

fn validate_source_dimensions(
    width: u32,
    height: u32,
    media_type: ImageMediaType,
) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("image dimensions must be non-zero".to_owned());
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| "image dimensions overflow".to_owned())?;
    if MAX_SOURCE_PIXELS < pixels {
        return Err(format!(
            "image has {pixels} decoded pixels; limit is {MAX_SOURCE_PIXELS}"
        ));
    }
    if media_type == ImageMediaType::Webp && MAX_WEBP_SOURCE_PIXELS < pixels {
        return Err(format!(
            "WebP image has {pixels} decoded pixels; limit is {MAX_WEBP_SOURCE_PIXELS}"
        ));
    }
    Ok(())
}

fn resize_for_mode(image: DynamicImage, mode: ImageMode) -> DynamicImage {
    let (width, height) = image.dimensions();
    let target = mode.dimensions(width, height);
    if target == (ImageDimensions { width, height }) {
        return image;
    }
    // Preserve the existing filter and rounding for fully opaque images.
    let filtered = match &image {
        DynamicImage::ImageRgba8(buf) => resize_alpha(buf, target),
        DynamicImage::ImageRgba16(buf) => resize_alpha(buf, target),
        DynamicImage::ImageLumaA8(buf) => resize_alpha(buf, target),
        DynamicImage::ImageLumaA16(buf) => resize_alpha(buf, target),
        _ => None,
    };
    let Some(filtered) = filtered else {
        return image.resize_exact(
            target.width,
            target.height,
            path_image_imageops::FilterType::Triangle,
        );
    };
    let filtered = DynamicImage::ImageRgba32F(filtered);
    match image {
        DynamicImage::ImageRgba8(_) => filtered.into_rgba8().into(),
        DynamicImage::ImageRgba16(_) => filtered.into_rgba16().into(),
        DynamicImage::ImageLumaA8(_) => filtered.into_luma_alpha8().into(),
        DynamicImage::ImageLumaA16(_) => filtered.into_luma_alpha16().into(),
        _ => unreachable!("only decoded alpha formats use premultiplied resize"),
    }
}

/// Multiply on read: avoid both a source-sized float copy and rounding
/// low-alpha colors to zero before filtering.
struct Premultiplied<'a, P: image::Pixel>(&'a image::ImageBuffer<P, Vec<P::Subpixel>>);

impl<P: image::Pixel> GenericImageView for Premultiplied<'_, P>
where
    P::Subpixel: Into<f32>,
{
    type Pixel = image::Rgba<f32>;

    fn dimensions(&self) -> (u32, u32) {
        self.0.dimensions()
    }

    fn get_pixel(&self, x: u32, y: u32) -> Self::Pixel {
        let max = <P::Subpixel as image::Primitive>::DEFAULT_MAX_VALUE.into();
        let [r, g, b, a] = self.0.get_pixel(x, y).to_rgba().0.map(Into::into);
        let alpha = a / max;
        let scale = alpha / max;
        image::Rgba([r * scale, g * scale, b * scale, alpha])
    }
}

fn resize_alpha<P: image::Pixel>(
    source: &image::ImageBuffer<P, Vec<P::Subpixel>>,
    target: ImageDimensions,
) -> Option<image::Rgba32FImage>
where
    P::Subpixel: Into<f32>,
{
    if source
        .pixels()
        .all(|pixel| pixel.alpha() == <P::Subpixel as image::Primitive>::DEFAULT_MAX_VALUE)
    {
        return None;
    }
    let mut filtered = path_image_imageops::resize(
        &Premultiplied(source),
        target.width,
        target.height,
        path_image_imageops::FilterType::Triangle,
    );
    for pixel in filtered.pixels_mut() {
        let [r, g, b, alpha] = pixel.0;
        if alpha > 0.0 {
            pixel.0 = [r / alpha, g / alpha, b / alpha, alpha];
        }
    }
    Some(filtered)
}

fn patch_count(width: u32, height: u32) -> u64 {
    u64::from(width)
        .div_ceil(PATCH_SIDE)
        .saturating_mul(u64::from(height).div_ceil(PATCH_SIDE))
}

fn reject_animation(bytes: &[u8], media_type: ImageMediaType) -> Result<(), String> {
    let animated = match media_type {
        ImageMediaType::Png => png_has_animation_chunk(bytes),
        ImageMediaType::Webp => webp_has_animation_chunk(bytes),
        ImageMediaType::Jpeg => false,
    };
    if animated {
        Err("animated images are not supported".to_owned())
    } else {
        Ok(())
    }
}

fn png_has_animation_chunk(bytes: &[u8]) -> bool {
    let mut offset = 8_usize;
    while offset
        .checked_add(12)
        .is_some_and(|chunk_end| chunk_end <= bytes.len())
    {
        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let kind = &bytes[offset + 4..offset + 8];
        if kind == b"acTL" {
            return true;
        }
        if kind == b"IDAT" || kind == b"IEND" {
            return false;
        }
        let Some(next) = offset
            .checked_add(12)
            .and_then(|offset| offset.checked_add(length))
        else {
            return false;
        };
        if bytes.len() < next {
            return false;
        }
        offset = next;
    }
    false
}

fn webp_has_animation_chunk(bytes: &[u8]) -> bool {
    let mut offset = 12_usize;
    while offset
        .checked_add(8)
        .is_some_and(|header_end| header_end <= bytes.len())
    {
        let kind = &bytes[offset..offset + 4];
        if kind == b"ANIM" || kind == b"ANMF" {
            return true;
        }
        let length = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let Some(next) = offset
            .checked_add(8)
            .and_then(|offset| offset.checked_add(length))
            .and_then(|offset| offset.checked_add(length % 2))
        else {
            return false;
        };
        if bytes.len() < next {
            return false;
        }
        offset = next;
    }
    false
}

#[cfg(test)]
mod tests;
