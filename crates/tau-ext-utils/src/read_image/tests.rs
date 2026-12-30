//! Regression coverage for bounded image preparation.

use std::path::Path;

use super::*;

/// Ensures an unchanged image keeps typed pixels and compact model metadata,
/// with one plain UI locator and no redundant detail block.
#[test]
fn blob_request_prepares_typed_content_without_path_authority() {
    let source = DynamicImage::new_rgb8(4, 3);
    let mut bytes = Cursor::new(Vec::new());
    source
        .write_to(&mut bytes, ImageFormat::Png)
        .expect("encode fixture");
    let key = BlobKey::from_digest(&"0".repeat(64)).expect("blob key");
    for text in [
        key.to_string(),
        tau_proto::blob_uri(&key),
        tau_proto::blob_reference(&key),
    ] {
        let request = ReadImageRequest::from_arguments(&CborValue::Map(vec![(
            CborValue::Text("key".to_owned()),
            CborValue::Text(text),
        )]))
        .expect("accepted argument spelling");
        let output = request.prepare(bytes.get_ref()).expect("same original");
        assert_eq!(output.display.args, tau_proto::blob_uri(&key));
        assert_eq!(render_image_result(&output), "size: 4x3");
    }
    let reference = tau_proto::blob_reference(&key);
    let request = ReadImageRequest::from_arguments(&CborValue::Map(vec![(
        CborValue::Text("key".to_owned()),
        CborValue::Text(reference.clone()),
    )]))
    .expect("request");
    let output = request.prepare(bytes.get_ref()).expect("prepare");
    assert_eq!(output.provider_content.len(), 1);
    assert!(matches!(
        output.provider_content.as_slice(),
        [ToolResultContentPart::Image(_)]
    ));
    assert_eq!(render_image_result(&output), "size: 4x3");
    let [ToolResultContentPart::Image(image)] = output.provider_content.as_slice() else {
        panic!("one typed image")
    };
    assert_eq!((image.width, image.height), (4, 3));
    assert_eq!(image.media_type, ImageMediaType::Webp);
    assert_eq!(image.detail, ImageDetail::High);
    assert!(!image.data.is_empty());
    assert_eq!(output.display.args, tau_proto::blob_uri(&key));
    assert_eq!(output.display.info_chips, ["4x3"]);
    assert_eq!(output.display.status_text, "ok");
    assert_eq!(output.display.stats.bytes, Some(image.data.len() as u64));
    assert!(output.display.payload.is_none());
    if let Ok(directory) = std::env::var("TAU_TOOL_UI_FIXTURE_DIR") {
        std::fs::write(
            Path::new(&directory).join("read-image.json"),
            serde_json::to_vec_pretty(&serde_json::json!([
                {"case":"image-prepared", "tool_name":"read_image", "display":output.display},
            ]))
            .expect("serialize samples"),
        )
        .expect("write samples");
    }
}

/// Ensures the public boundary accepts canonical blob references and bare
/// keys, but does not retain the retired filesystem path union.
#[test]
fn blob_request_rejects_path_and_noncanonical_key() {
    let path_only = CborValue::Map(vec![(
        CborValue::Text("path".to_owned()),
        CborValue::Text("fixture.png".to_owned()),
    )]);
    assert!(ReadImageRequest::from_arguments(&path_only).is_err());
    let invalid = CborValue::Map(vec![(
        CborValue::Text("key".to_owned()),
        CborValue::Text("not-a-key".to_owned()),
    )]);
    assert!(ReadImageRequest::from_arguments(&invalid).is_err());
    let key = BlobKey::from_digest(&"1".repeat(64)).expect("blob key");
    let bare = CborValue::Map(vec![(
        CborValue::Text("key".to_owned()),
        CborValue::Text(key.to_string()),
    )]);
    assert!(ReadImageRequest::from_arguments(&bare).is_ok());
}

/// Ensures every supported source format yields valid WebP at the same size.
#[test]
fn prepares_png_jpeg_and_webp() {
    for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
        let source = DynamicImage::new_rgb8(3, 2);
        let mut bytes = Cursor::new(Vec::new());
        source.write_to(&mut bytes, format).expect("encode fixture");
        let prepared =
            prepare_image(bytes.get_ref(), ImageMode::High, None).expect("prepare image");
        assert_eq!(prepared.content.media_type, ImageMediaType::Webp);
        assert_eq!((prepared.content.width, prepared.content.height), (3, 2));
        assert_eq!(decode_prepared(&prepared).dimensions(), (3, 2));
    }
}

/// Compare the actual encodings on flat UI-like detail and high-entropy
/// pixels. A lossy winner must still preserve dimensions and alpha.
#[test]
fn smallest_webp_wins_for_flat_and_noisy_rasters() {
    let mut state = 1_u32;
    for noisy in [false, true] {
        let raster = image::RgbaImage::from_fn(192, 128, |x, y| {
            let alpha = if x < 16 {
                0
            } else if x < 32 {
                128
            } else {
                255
            };
            let rgb = if noisy {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state.to_le_bytes()
            } else if (x % 9 == 0 && y % 12 < 7) || (y % 12 == 6 && x % 9 < 5) {
                [234, 211, 147, 0]
            } else {
                [20, 32, 44, 0]
            };
            image::Rgba([rgb[0], rgb[1], rgb[2], alpha])
        });
        let encoder = webp::Encoder::from_rgba(&raster, raster.width(), raster.height());
        let mut config = webp::WebPConfig::new().expect("WebP config");
        config.method = 6;
        config.quality = 80.0;
        config.lossless = 1;
        config.exact = 1;
        let lossless = encoder
            .encode_advanced(&config)
            .expect("lossless candidate");
        config.lossless = 0;
        config.exact = 0;
        let lossy = encoder.encode_advanced(&config).expect("lossy candidate");
        assert_eq!(lossy.len() < lossless.len(), noisy);

        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(raster.clone())
            .write_to(&mut bytes, ImageFormat::Png)
            .expect("source PNG");
        let prepared = prepare_image(bytes.get_ref(), ImageMode::High, None).expect("prepare");
        assert_eq!(prepared.content.media_type, ImageMediaType::Webp);
        assert_eq!(prepared.content.data.len(), lossless.len().min(lossy.len()));
        let actual = decode_prepared(&prepared).into_rgba8();
        assert_eq!(actual.dimensions(), raster.dimensions());
        if noisy {
            assert!(
                actual
                    .pixels()
                    .zip(raster.pixels())
                    .all(|(actual, expected)| actual[3] == expected[3])
            );
        } else {
            assert_eq!(actual, raster);
        }
    }
}

/// Expand 8-bit grayscale without changing its values, and preserve native
/// 16-bit samples rather than reducing them to 8-bit WebP.
#[test]
fn prepares_grayscale_at_native_bit_depth() {
    for (source, mime) in [
        (
            DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_pixel(
                8,
                8,
                image::LumaA([91, 127]),
            )),
            ImageMediaType::Webp,
        ),
        (
            DynamicImage::ImageLuma16(image::ImageBuffer::from_fn(8, 8, |x, y| {
                image::Luma([12345 + (x * y) as u16])
            })),
            ImageMediaType::Png,
        ),
    ] {
        let mut bytes = Cursor::new(Vec::new());
        source
            .write_to(&mut bytes, ImageFormat::Png)
            .expect("source PNG");
        let prepared = prepare_image(bytes.get_ref(), ImageMode::High, None).expect("prepare");
        assert_eq!(prepared.content.media_type, mime);
        assert_eq!(
            decode_prepared(&prepared).into_rgba16(),
            source.into_rgba16()
        );
    }
}

/// Decode the canonical bytes and confirm their format agrees with the
/// advertised media type.
fn decode_prepared(prepared: &PreparedImage) -> DynamicImage {
    let expected_format = match prepared.content.media_type {
        ImageMediaType::Png => ImageFormat::Png,
        ImageMediaType::Jpeg => ImageFormat::Jpeg,
        ImageMediaType::Webp => ImageFormat::WebP,
    };
    let data = &prepared.content.data;
    assert_eq!(
        image::guess_format(data).expect("encoded format"),
        expected_format
    );
    image::load_from_memory_with_format(data, expected_format).expect("decode prepared image")
}

/// Ensures extension or filename claims cannot make unsupported bytes cross
/// the typed image boundary.
#[test]
fn rejects_non_raster_input() {
    let error = prepare_image(b"<svg/>", ImageMode::High, None)
        .err()
        .expect("SVG is unsupported");
    assert!(error.contains("unsupported image format"));
}

/// Ensures high-detail preparation resizes large square images to the patch
/// budget rather than allowing provider cost to escape the local bound.
#[test]
fn high_detail_resize_obeys_patch_budget() {
    let image = DynamicImage::new_rgba8(3000, 3000);
    let resized = resize_for_mode(image, ImageMode::High);
    assert!(resized.width() <= MAX_HIGH_SIDE);
    assert!(resized.height() <= MAX_HIGH_SIDE);
    assert!(patch_count(resized.width(), resized.height()) <= MAX_HIGH_PATCHES);
}

/// Locks the compatibility profile's representative geometry so adding the
/// experimental profile cannot silently lower bare-call fidelity.
#[test]
fn high_mode_preserves_existing_geometry() {
    for (source, expected) in [
        ((1920, 1080), (1920, 1080)),
        ((2560, 1440), (2048, 1152)),
        ((2560, 1600), (2007, 1248)),
        ((3840, 2160), (2048, 1152)),
        ((2048, 2048), (1600, 1600)),
        ((8192, 1), (2048, 1)),
    ] {
        let target = ImageMode::High.dimensions(source.0, source.1);
        assert_eq!((target.width, target.height), expected);
    }
}

/// Quantifies representative experimental overview outputs and proves both
/// documented geometry budgets hold for desktop, square, and panoramic
/// views.
#[test]
fn overview_fixture_geometry_is_deterministic_and_bounded() {
    for (source, expected, expected_patches) in [
        ((1920, 1080), (1024, 576), 576),
        ((2560, 1440), (1024, 576), 576),
        ((2048, 2048), (768, 768), 576),
        ((1280, 900), (913, 640), 580),
        ((1440, 6000), (245, 1024), 256),
        ((1, 8192), (1, 1024), 32),
    ] {
        let resized = ImageMode::Overview.dimensions(source.0, source.1);
        assert_eq!((resized.width, resized.height), expected);
        assert_eq!(patch_count(resized.width, resized.height), expected_patches);
        assert!(resized.width.max(resized.height) <= MAX_OVERVIEW_SIDE);
        assert!(expected_patches <= MAX_OVERVIEW_PATCHES);
    }
}

/// Ensures crop extents reject zero, out-of-bounds, and overflowing inputs
/// rather than wrapping or relying on image-library clipping behavior.
#[test]
fn region_validation_rejects_invalid_extents() {
    assert!(
        ImageRegion {
            x: 0,
            y: 0,
            width: 0,
            height: 1
        }
        .validate(10, 10)
        .is_err()
    );
    assert!(
        ImageRegion {
            x: 9,
            y: 0,
            width: 2,
            height: 1
        }
        .validate(10, 10)
        .is_err()
    );
    assert!(
        ImageRegion {
            x: u32::MAX,
            y: 0,
            width: 2,
            height: 1,
        }
        .validate(u32::MAX, 10)
        .is_err()
    );
    assert!(
        ImageRegion {
            x: 2,
            y: 3,
            width: 8,
            height: 7,
        }
        .validate(10, 10)
        .is_ok()
    );
}

/// Ensures the argument boundary rejects signed and oversized coordinates
/// before file I/O rather than coercing them into a different crop.
#[test]
fn region_parser_rejects_negative_and_oversized_coordinates() {
    let arguments = |x: i64| {
        CborValue::Map(vec![(
            CborValue::Text("region".to_owned()),
            CborValue::Map(vec![
                (
                    CborValue::Text("x".to_owned()),
                    CborValue::Integer(x.into()),
                ),
                (
                    CborValue::Text("y".to_owned()),
                    CborValue::Integer(0.into()),
                ),
                (
                    CborValue::Text("width".to_owned()),
                    CborValue::Integer(1.into()),
                ),
                (
                    CborValue::Text("height".to_owned()),
                    CborValue::Integer(1.into()),
                ),
            ]),
        )])
    };
    assert!(ImageRegion::from_arguments(&arguments(-1)).is_err());
    assert!(ImageRegion::from_arguments(&arguments(i64::from(u32::MAX) + 1)).is_err());
}

/// Proves an oriented-source crop retains native selected pixels before the
/// experimental overview transform is considered.
#[test]
fn crop_precedes_mode_resize() {
    let source = DynamicImage::new_rgb8(1200, 800);
    let mut bytes = Cursor::new(Vec::new());
    source
        .write_to(&mut bytes, ImageFormat::Png)
        .expect("encode crop-order fixture");
    let prepared = prepare_image(
        bytes.get_ref(),
        ImageMode::Overview,
        Some(ImageRegion {
            x: 300,
            y: 200,
            width: 800,
            height: 400,
        }),
    )
    .expect("prepare overview crop");
    assert_eq!(
        (prepared.content.width, prepared.content.height),
        (800, 400)
    );
    assert_eq!(
        patch_count(prepared.content.width, prepared.content.height),
        325
    );
}

/// Hidden colors must not bleed into a red edge or darken it.
#[test]
fn resized_edge_ignores_transparent_rgb() {
    let resize = |hidden_blue| {
        let source = image::RgbaImage::from_fn(2048, 1, |x, _| {
            if x < 1024 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, hidden_blue, 0])
            }
        });
        resize_for_mode(source.into(), ImageMode::Overview).into_rgba8()
    };
    let black = resize(0);
    assert_eq!(black, resize(255));
    let edge = black.get_pixel(512, 0).0;
    assert!((1..255).contains(&edge[3]));
    assert_eq!(edge[..3], [255, 0, 0]);
    assert_eq!(black.get_pixel(513, 0).0, [0; 4]);
}

/// Even very faint colors keep their low bits after filtering and PNG encoding.
#[test]
fn resized_grayscale_alpha_preserves_16_bit_samples() {
    let source = DynamicImage::ImageLumaA16(image::ImageBuffer::from_pixel(
        2048,
        1,
        image::LumaA([12345, 1]),
    ));
    let mut bytes = Cursor::new(Vec::new());
    source
        .write_to(&mut bytes, ImageFormat::Png)
        .expect("encode fixture");
    let prepared = prepare_image(bytes.get_ref(), ImageMode::Overview, None).expect("prepare");
    assert_eq!(prepared.content.media_type, ImageMediaType::Png);
    let actual = decode_prepared(&prepared);
    assert_eq!(actual.width(), 1024);
    assert_eq!(
        actual
            .as_luma_alpha16()
            .expect("grayscale alpha")
            .get_pixel(512, 0)
            .0,
        [12345, 1]
    );
}

/// Fine strokes and a crop-edge border must be sampled directly from the crop,
/// even when patch rounding reduces the proportional output several times.
#[test]
fn patch_bounded_crop_samples_fine_detail_once() {
    let region = ImageRegion {
        x: 1,
        y: 1,
        width: 1280,
        height: 900,
    };
    let source = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(1282, 902, |x, y| {
        let rgba = match (x, y) {
            (0 | 1281, _) | (_, 0 | 901) => [0, 255, 0, 255],
            (1 | 1280, _) | (_, 1 | 900) => [0, 0, 255, 255],
            (x, 400..420) if x % 4 == 0 => [0, 0, 0, 255],
            (x, 400..420) if x % 4 == 1 => [128, 128, 128, 255],
            _ => [255, 255, 255, 255],
        };
        image::Rgba(rgba)
    }));
    let mut bytes = Cursor::new(Vec::new());
    source
        .write_to(&mut bytes, ImageFormat::Png)
        .expect("encode fine-detail fixture");

    let prepared = prepare_image(bytes.get_ref(), ImageMode::Overview, Some(region))
        .expect("prepare patch-bounded crop");
    let expected = source.crop_imm(1, 1, 1280, 900).resize_exact(
        913,
        640,
        path_image_imageops::FilterType::Triangle,
    );
    let actual = decode_prepared(&prepared);

    assert_eq!(
        (prepared.content.width, prepared.content.height),
        (913, 640)
    );
    assert_eq!(actual.into_rgba8(), expected.into_rgba8());
}

/// Ensures an explicit full-source region is a semantic no-op and therefore
/// can avoid allocating a duplicate full decoded raster.
#[test]
fn explicit_full_region_preserves_canonical_output() {
    let source = DynamicImage::new_rgb8(32, 24);
    let mut bytes = Cursor::new(Vec::new());
    source
        .write_to(&mut bytes, ImageFormat::Png)
        .expect("encode full-region fixture");
    let implicit =
        prepare_image(bytes.get_ref(), ImageMode::High, None).expect("implicit full image");
    let explicit = prepare_image(
        bytes.get_ref(),
        ImageMode::High,
        Some(ImageRegion::full(32, 24)),
    )
    .expect("explicit full image");
    assert_eq!(implicit.content.data, explicit.content.data);
}

/// Ensures region coordinates are validated against the EXIF-oriented
/// raster, not the decoder's pre-orientation dimensions, and crop
/// before preparation.
#[test]
fn exif_orientation_precedes_region_crop() {
    let source = DynamicImage::new_rgb8(4, 2);
    let mut jpeg = Cursor::new(Vec::new());
    source
        .write_to(&mut jpeg, ImageFormat::Jpeg)
        .expect("encode JPEG fixture");
    let jpeg = jpeg_with_orientation(jpeg.into_inner(), 6);
    let region = ImageRegion {
        x: 0,
        y: 2,
        width: 2,
        height: 2,
    };

    let prepared =
        prepare_image(&jpeg, ImageMode::High, Some(region)).expect("prepare oriented crop");
    assert_eq!((prepared.oriented_width, prepared.oriented_height), (2, 4));
    assert_eq!(prepared.region, region);
    assert_eq!(
        (prepared.content.width, prepared.content.height),
        (region.width, region.height)
    );
    let mut decoder = ImageReader::new(Cursor::new(&prepared.content.data))
        .with_guessed_format()
        .expect("prepared format")
        .into_decoder()
        .expect("prepared decoder");
    assert!(decoder.exif_metadata().expect("prepared EXIF").is_none());
}

/// Add a minimal little-endian EXIF APP1 orientation segment to a JPEG
/// generated by image-rs, keeping the binary fixture deterministic.
fn jpeg_with_orientation(jpeg: Vec<u8>, orientation: u16) -> Vec<u8> {
    assert!(jpeg.starts_with(&[0xff, 0xd8]));
    let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    exif.extend_from_slice(&orientation.to_le_bytes());
    exif.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let segment_length = u16::try_from(exif.len() + 2).expect("small EXIF segment");
    let mut oriented = Vec::with_capacity(jpeg.len() + exif.len() + 4);
    oriented.extend_from_slice(&jpeg[..2]);
    oriented.extend_from_slice(&[0xff, 0xe1]);
    oriented.extend_from_slice(&segment_length.to_be_bytes());
    oriented.extend_from_slice(&exif);
    oriented.extend_from_slice(&jpeg[2..]);
    oriented
}

/// Ensures a 4096-square RGBA16 decode is rejected from decoder-reported
/// bytes before allocating its roughly 128 MiB output buffer.
#[test]
fn rejects_rgba16_sized_decode_allocation() {
    let rgba16_bytes = 4096_u64 * 4096 * 8;
    assert!(
        validate_decoded_allocation(ImageMediaType::Png, rgba16_bytes)
            .expect_err("oversized decoded allocation")
            .contains("limit")
    );
}

/// Ensures WebP's decoder workspace uncertainty receives a stricter source
/// pixel limit than PNG and JPEG.
#[test]
fn rejects_webp_above_workspace_pixel_budget() {
    assert!(validate_source_dimensions(2048, 2049, ImageMediaType::Webp).is_err());
    assert!(validate_source_dimensions(2048, 2049, ImageMediaType::Png).is_ok());
}

/// Ensures APNG and animated-WebP control chunks are rejected before any
/// frame decode, even when the generic image decoder would expose frame
/// one.
#[test]
fn rejects_png_and_webp_animation_chunks() {
    let mut apng = b"\x89PNG\r\n\x1a\n".to_vec();
    apng.extend_from_slice(&0_u32.to_be_bytes());
    apng.extend_from_slice(b"acTL");
    apng.extend_from_slice(&0_u32.to_be_bytes());
    assert!(reject_animation(&apng, ImageMediaType::Png).is_err());

    let mut webp = b"RIFF\x00\x00\x00\x00WEBP".to_vec();
    webp.extend_from_slice(b"ANIM");
    webp.extend_from_slice(&0_u32.to_le_bytes());
    assert!(reject_animation(&webp, ImageMediaType::Webp).is_err());
}

/// Ensures image debug output exposes metadata but never raw pixel bytes.
#[test]
fn image_content_debug_redacts_bytes() {
    let image = ImageContent {
        media_type: ImageMediaType::Png,
        data: vec![1, 2, 3, 4].into(),
        width: 1,
        height: 1,
        detail: ImageDetail::High,
    };
    let debug = format!("{image:?}");
    assert!(debug.contains("<4 bytes>"));
    assert!(!debug.contains("[1, 2, 3, 4]"));
}

/// Render the exact canonical model text, including headers and any prose body.
fn render_image_result(output: &ReadImageOutput) -> String {
    let mut text = String::new();
    tau_proto::write_provider_tool_result_text(
        &output.result,
        tau_proto::ProviderToolResultStatus::Success,
        &mut text,
    )
    .expect("render success");
    text
}

/// Keeps source coordinates available only when crop or downsampling changes
/// the delivered raster, without altering typed image detail or crop pixels.
#[test]
fn compact_metadata_tracks_delivered_and_full_source_sizes() {
    let source = DynamicImage::new_rgb8(2560, 1440);
    let mut bytes = Cursor::new(Vec::new());
    source
        .write_to(&mut bytes, ImageFormat::Png)
        .expect("fixture");
    for (mode, region, expected) in [
        (
            ImageMode::High,
            None,
            "size: 2048x1152\nsource_size: 2560x1440",
        ),
        (
            ImageMode::Overview,
            None,
            "size: 1024x576\nsource_size: 2560x1440",
        ),
        (
            ImageMode::High,
            Some(ImageRegion {
                x: 50,
                y: 40,
                width: 100,
                height: 120,
            }),
            "size: 100x120\nsource_size: 2560x1440",
        ),
        (
            ImageMode::Overview,
            Some(ImageRegion {
                x: 50,
                y: 40,
                width: 2000,
                height: 1000,
            }),
            "size: 1024x512\nsource_size: 2560x1440",
        ),
    ] {
        let key = BlobKey::from_digest(&"0".repeat(64)).expect("key");
        let output = ReadImageRequest {
            key,
            mode,
            requested_region: region,
        }
        .prepare(bytes.get_ref())
        .expect("prepare");
        assert_eq!(render_image_result(&output), expected);
        let Some(ToolUsePayload::Text { text }) = &output.display.payload else {
            panic!("transformed image details")
        };
        let expected_details = if let Some(region) = region {
            format!(
                "Source: 2560x1440\nCrop: {},{} {}x{}",
                region.x, region.y, region.width, region.height
            )
        } else {
            "Source: 2560x1440".to_owned()
        };
        assert_eq!(text, &expected_details);
        let [ToolResultContentPart::Image(image)] = output.provider_content.as_slice() else {
            panic!("typed image")
        };
        let prepared = prepare_image(bytes.get_ref(), mode, region).expect("reference preparation");
        assert_eq!(image, &prepared.content);
        assert_eq!(image.detail, ImageDetail::High);
        assert_eq!(
            tau_proto::cbor_text_field(&output.result, "size"),
            Some(format!("{}x{}", image.width, image.height))
        );
    }
}

/// Reports oriented rather than raw source dimensions after a crop, and omits
/// redundant source dimensions for uncropped and explicit full-image reads.
#[test]
fn compact_metadata_uses_oriented_source_coordinates() {
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::new_rgb8(4, 2)
        .write_to(&mut bytes, ImageFormat::Jpeg)
        .expect("fixture");
    let bytes = jpeg_with_orientation(bytes.into_inner(), 6);
    for (region, expected) in [
        (None, "size: 2x4"),
        (Some(ImageRegion::full(2, 4)), "size: 2x4"),
        (
            Some(ImageRegion {
                x: 0,
                y: 2,
                width: 2,
                height: 2,
            }),
            "size: 2x2\nsource_size: 2x4",
        ),
    ] {
        let key = BlobKey::from_digest(&"0".repeat(64)).expect("key");
        let output = ReadImageRequest {
            key,
            mode: ImageMode::High,
            requested_region: region,
        }
        .prepare(&bytes)
        .expect("prepare");
        assert_eq!(render_image_result(&output), expected);
        if region.is_some_and(|region| region != ImageRegion::full(2, 4)) {
            assert!(matches!(
                &output.display.payload,
                Some(ToolUsePayload::Text { text }) if text == "Source: 2x4\nCrop: 0,2 2x2"
            ));
        } else {
            assert!(output.display.payload.is_none());
        }
    }
}
