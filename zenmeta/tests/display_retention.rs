use zencodec::advanced::MetadataFields;
use zencodec::exif::Retention;
use zencodec::{Metadata, MetadataPolicy};
use zenpixels::GainMapMetadata;
use zenpixels::hdr::DiffuseWhite;

#[test]
fn source_xmp_is_dropped_but_render_fields_survive() {
    let params = GainMapMetadata::sdr_to_hdr_stops(2.0).unwrap();
    let meta = Metadata::none()
        .with_xmp(b"private source XMP".to_vec())
        .with_cicp(zencodec::Cicp::SRGB);
    let clean =
        zenmeta::display::filter_for_gain_map(&meta, &params, &MetadataPolicy::ColorAndRotation)
            .unwrap();
    assert!(clean.xmp.is_none());
    assert_eq!(clean.cicp, meta.cicp);
}

#[test]
fn cannot_drop_luminance_or_construct_invalid_gain_parameters() {
    let params = GainMapMetadata::sdr_to_hdr_stops(2.0).unwrap();
    let meta = Metadata::none().with_diffuse_white(DiffuseWhite::new(100.0).unwrap());
    let policy = MetadataPolicy::Custom(MetadataFields::KEEP_ALL.with_hdr(Retention::Discard));
    assert!(matches!(
        zenmeta::display::filter_for_gain_map(&meta, &params, &policy),
        Err(zenmeta::display::Error::RemovedSignal(
            zenmeta::display::RenderSignal::HdrLuminance
        ))
    ));
    // Invalid gain-map parameters cannot be constructed as GainMapMetadata at all.
    assert!(GainMapMetadata::sdr_to_hdr_stops(0.0).is_none());
    assert!(GainMapMetadata::sdr_to_hdr_stops(f32::NAN).is_none());
}
