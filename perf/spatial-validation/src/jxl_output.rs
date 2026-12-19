//! Interpret actual requested output, not merely the embedded source profile.
use super::{
    image_items::{ImageGeometry, Rect},
    image_output::{
        Auxiliary, AuxiliaryKind, ColorContribution, ImageInterpretation, ImageOutput,
        SourceSampleFormat, Values,
    },
    jxl_items::Plane,
    tiff_region::Failure,
};
use std::{io::Error, sync::Arc};
use zenjxl_decoder::api::{
    ExtraChannel, JxlBasicInfo, JxlBitDepth, JxlColorProfile, JxlColorType, JxlExtraChannelDetails,
    JxlPixelFormat,
};
use zenpixels::{
    AlphaMode, ChannelOrder, ColorSpace, Orientation, PixelBuf, PixelFormat, RenderingIntent,
    SampleLayout, SampleType,
};

/// Retain native source facts without treating them as an output profile or
/// as metadata approved for passthrough.
pub struct JxlSourceFacts {
    pub header: JxlBasicInfo,
    pub embedded_color: JxlColorProfile,
    pub frame_index: usize,
    pub frame_name: String,
    pub is_last: bool,
    pub frame_timecode: Option<u32>,
    pub extra_details: Vec<JxlExtraChannelDetails>,
}

/// Frozen with the actual local samples. Reference slots are scoped by image's
/// opened-source identity; they are not collection item indices or portable IDs.
#[derive(Clone, Debug)]
pub struct JxlRawLayer {
    pub image: super::image_items::ImageId,
    pub native: zenjxl_decoder::api::JxlLayerInfo,
}

pub fn adopt(
    planes: Vec<Plane>,
    source: JxlSourceFacts,
    format: &JxlPixelFormat,
    profile: &JxlColorProfile,
    timing: Option<zencodec::frame::FrameTiming>,
    spot_colors_rendered: bool,
    layer: Option<JxlRawLayer>,
) -> Result<ImageOutput, Failure> {
    let info = &source.header;
    let order = match format.color_type {
        JxlColorType::Grayscale => ChannelOrder::Gray,
        JxlColorType::GrayscaleAlpha => ChannelOrder::GrayAlpha,
        JxlColorType::Rgb => ChannelOrder::Rgb,
        JxlColorType::Rgba => ChannelOrder::Rgba,
        JxlColorType::Bgra => ChannelOrder::Bgra,
        JxlColorType::Cmyk => ChannelOrder::CmykInverted,
        JxlColorType::Bgr => return Err(Error::other("BGR interpretation is unqualified").into()),
    };
    let alpha = if order.has_alpha_slot() {
        let channel = info
            .extra_channels
            .iter()
            .find(|ec| ec.ec_type == ExtraChannel::Alpha)
            .ok_or_else(|| Error::other("output alpha has no source declaration"))?;
        alpha_mode(channel.alpha_associated)
    } else {
        AlphaMode::None
    };
    let icc = match profile {
        JxlColorProfile::Icc(bytes) => bytes.clone(),
        JxlColorProfile::Simple(encoding) => encoding
            .maybe_create_profile()?
            .ok_or_else(|| Error::other("native output color cannot be represented by ICC"))?,
    };
    let mut planes = planes.into_iter();
    let color = planes
        .next()
        .ok_or_else(|| Error::other("missing native color plane"))?;
    let (width, height) = (u32::try_from(color.width)?, u32::try_from(color.height)?);
    let sample_layout = SampleLayout::try_new(SampleType::F32, order).map_err(|_| {
        Error::new(
            std::io::ErrorKind::Unsupported,
            "native output layout has no pixel format",
        )
    })?;
    let color_space = if order.is_cmyk_family() {
        // Native JXL values have reversed ink polarity. An ICC profile alone
        // does not declare this; preserve it in the converter's format input.
        ColorSpace::cmyk(true, AlphaMode::None, Some(Arc::<[u8]>::from(icc)))
    } else {
        let color_channels = if order.is_gray_family() { 1 } else { 3 };
        ColorSpace::icc(
            Arc::<[u8]>::from(icc),
            color_channels,
            alpha,
            RenderingIntent::RelativeColorimetric,
        )
    };
    let pixel_format = PixelFormat::new(sample_layout, color_space)?;
    let pixels = PixelBuf::from_storage_parts(
        zenpixels::PixelStorage::from(color.bytes),
        0,
        width,
        height,
        color.stride,
        pixel_format,
    )?;
    let mut extras = Vec::new();
    extras.try_reserve_exact(info.extra_channels.len())?;
    if source.extra_details.len() != info.extra_channels.len() {
        return Err(Error::other("extra-channel interpretation count differs from source").into());
    }
    for (ec, details) in info.extra_channels.iter().zip(&source.extra_details) {
        let plane = planes
            .next()
            .ok_or_else(|| Error::other("missing requested native extra channel"))?;
        if plane.channels != 1 {
            return Err(Error::other("extra plane has multiple channels").into());
        }
        let kind = match ec.ec_type {
            ExtraChannel::Alpha => AuxiliaryKind::Alpha(alpha_mode(ec.alpha_associated)),
            ExtraChannel::Depth => AuxiliaryKind::Depth,
            ExtraChannel::SpotColor => {
                let [r, g, b, solidity] = details
                    .spot_color
                    .ok_or_else(|| Error::other("missing spot color parameters"))?;
                let contribution = if spot_colors_rendered {
                    ColorContribution::Applied
                } else {
                    ColorContribution::Separate
                };
                let ink = zenpixels::SpotColor::source_rgb([r, g, b], solidity, contribution)
                    .ok_or_else(|| Error::other("invalid spot color parameters"))?;
                AuxiliaryKind::SpotColor(ink)
            }
            ExtraChannel::SelectionMask => AuxiliaryKind::SelectionMask,
            ExtraChannel::Black => AuxiliaryKind::Black { inverted: true },
            ExtraChannel::CFA => AuxiliaryKind::Cfa {
                channel: details
                    .cfa_channel
                    .ok_or_else(|| Error::other("CFA channel is missing source index"))?,
            },
            ExtraChannel::Thermal => AuxiliaryKind::Thermal,
            other => AuxiliaryKind::Unknown(other as u32),
        };
        extras.push((
            Auxiliary {
                kind,
                name: ec.name.clone(),
                source_sample_format: match details.bit_depth {
                    JxlBitDepth::Int { bits_per_sample } => SourceSampleFormat::Integer {
                        bits: bits_per_sample,
                        signed: false,
                    },
                    JxlBitDepth::Float {
                        bits_per_sample,
                        exponent_bits_per_sample,
                    } => SourceSampleFormat::Float {
                        bits: bits_per_sample,
                        exponent_bits: exponent_bits_per_sample,
                    },
                },
                source_dim_shift: ec.dim_shift,
            },
            Values::new(
                plane.bytes,
                u32::try_from(plane.width)?,
                u32::try_from(plane.height)?,
                plane.stride,
                SampleType::F32,
            )?,
        ));
    }
    if planes.next().is_some() {
        return Err(Error::other("unidentified native extra plane").into());
    }
    let canvas = layer
        .as_ref()
        .map_or(info.coded_size, |layer| layer.native.size);
    let geometry = ImageGeometry {
        canvas_width: u32::try_from(canvas.0)?,
        canvas_height: u32::try_from(canvas.1)?,
        region: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
    };
    let orientation = Orientation::from_exif(info.orientation as u8)
        .ok_or_else(|| Error::other("invalid JXL orientation"))?;
    let mut interpretation = ImageInterpretation::packed(geometry, orientation);
    interpretation.timing = timing;
    if let Some(layer) = &layer {
        interpretation.placement = Some(zencodec::image::Placement {
            canvas: (
                u32::try_from(info.coded_size.0)?,
                u32::try_from(info.coded_size.1)?,
            ),
            origin: (
                i64::from(layer.native.origin.0),
                i64::from(layer.native.origin.1),
            ),
        });
    }
    interpretation.source_details.insert(source);
    if let Some(layer) = layer {
        interpretation.source_details.insert(layer);
    }
    ImageOutput::packed(pixels, extras, interpretation).map_err(Into::into)
}

fn alpha_mode(associated: bool) -> AlphaMode {
    if associated {
        AlphaMode::Premultiplied
    } else {
        AlphaMode::Straight
    }
}
