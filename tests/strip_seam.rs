use zencodec::{
    UnsupportedOperation,
    encode::{EncodeOutput, EncodePlan, OutputTiming, RowEncoder},
};
use zenpixels::{PixelView, PlanarView, PlaneFormat, PlaneRole, PlaneView, RasterView, SampleType};
struct Packed {
    plan: EncodePlan,
    ptr: usize,
    calls: usize,
}
impl RowEncoder for Packed {
    type Error = UnsupportedOperation;
    fn reject(e: Self::Error) -> Self::Error {
        e
    }
    fn plan(&self) -> &EncodePlan {
        &self.plan
    }
    fn push_rows(&mut self, p: PixelView<'_>) -> Result<(), Self::Error> {
        assert_eq!(p.row(0).as_ptr() as usize, self.ptr);
        assert_eq!(p.stride_bytes(), 9);
        self.calls += 1;
        Ok(())
    }
    fn finish_output(
        self,
    ) -> Result<zencodec::output_patch::OutputFinish<EncodeOutput>, Self::Error> {
        Err(UnsupportedOperation::RowLevelEncode)
    }
}
#[test]
fn packed_fallback_preserves_pointer_and_stride_and_refuses_planes() {
    let bytes = [1u8; 15];
    let pixels = PixelView::new(&bytes, 2, 2, 9, &zenpixels::formats::RGB8_SRGB).unwrap();
    let mut enc = Packed {
        plan: EncodePlan::rows(OutputTiming::AT_FINISH),
        ptr: bytes.as_ptr() as usize,
        calls: 0,
    };
    enc.push_strip(RasterView::from(pixels).into_strip().unwrap())
        .unwrap();
    assert_eq!(enc.calls, 1);
    let p = PlaneView::from_samples(
        &bytes[..4],
        2,
        2,
        2,
        PlaneFormat::new(PlaneRole::Y, SampleType::U8),
    )
    .unwrap();
    let planar = PlanarView::new(2, 2, &[p]).unwrap();
    assert_eq!(
        enc.push_strip(RasterView::from(planar).into_strip().unwrap()),
        Err(UnsupportedOperation::PixelFormat)
    );
    assert_eq!(enc.calls, 1);
}
