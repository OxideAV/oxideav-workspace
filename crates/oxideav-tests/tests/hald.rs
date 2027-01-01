//! Pass a generated standard Hald image through the registered colour filter.
use oxideav_core::{
    Frame, PixelFormat, Result, RuntimeContext, SourceOutput, TimeBase, VideoFrame,
    filter::{FilterContext, PortSpec},
};
use serde_json::json;

#[derive(Default)]
struct Pictures(Vec<VideoFrame>);

impl FilterContext for Pictures {
    fn emit(&mut self, port: usize, frame: Frame) -> Result<()> {
        assert_eq!(port, 0);
        let Frame::Video(image) = frame else {
            panic!("expected a video frame")
        };
        self.0.push(image);
        Ok(())
    }
}

#[test]
fn generated_identity_grades_an_odd_sized_clip_at_native_precision() {
    let mut ctx = RuntimeContext::new();
    oxideav_meta::register_all(&mut ctx);
    for (depth, format, bytes) in [
        ("8", PixelFormat::Rgb24, 1),
        ("16", PixelFormat::Rgb48Le, 2),
        ("float", PixelFormat::RgbF32Le, 4),
    ] {
        let generate = |spec: &str, w, h| {
            let uri = format!("generate://{spec}&channels=rgb&depth={depth}");
            let SourceOutput::Frames(mut src) = ctx.sources.open(&uri).unwrap() else {
                panic!("expected a frame source for {uri}");
            };
            let params = src.params();
            assert_eq!(
                (params.width, params.height, params.pixel_format),
                (Some(w), Some(h), Some(format)),
                "{uri}"
            );
            src.next_frame().unwrap()
        };
        let cube = generate("hald?level=3", 27, 27);
        let mut src = generate("plasma?seed=77&w=17&h=9", 17, 9);
        let inputs = [
            PortSpec::video("clip", 17, 9, format, TimeBase::new(1, 30)),
            PortSpec::video("table", 27, 27, format, TimeBase::new(1, 1)),
        ];
        for interp in ["trilinear", "tetrahedral"] {
            let options = json!({"interpolation":interp, "repeat":true});
            let mut filter = ctx.filters.make("hald-clut", &options, &inputs).unwrap();
            let mut sink = Pictures::default();
            filter.push(&mut sink, 1, &cube).unwrap();
            assert!(sink.0.is_empty());
            for pts in [0, 1] {
                let Frame::Video(ref mut image) = src else {
                    panic!()
                };
                image.pts = Some(pts);
                filter.push(&mut sink, 0, &src).unwrap();
            }
            let Frame::Video(ref image) = src else {
                panic!()
            };
            assert_eq!(sink.0.len(), 2);
            let read = |chunk: &[u8]| match bytes {
                1 => chunk[0] as f32,
                2 => u16::from_le_bytes(chunk.try_into().unwrap()) as f32,
                _ => f32::from_le_bytes(chunk.try_into().unwrap()),
            };
            for (i, out) in sink.0.iter().enumerate() {
                assert_eq!(out.pts, Some(i as i64));
                assert_eq!(out.planes[0].stride, 17 * 3 * bytes);
                let actual = &out.planes[0].data;
                let original = &image.planes[0].data;
                assert_eq!(actual.len(), 17 * 9 * 3 * bytes);
                assert_eq!(actual.len(), original.len());
                let eps = if bytes == 4 { 3. * f32::EPSILON } else { 1. };
                for (a, b) in actual.chunks_exact(bytes).zip(original.chunks_exact(bytes)) {
                    assert!(
                        (read(a) - read(b)).abs() <= eps,
                        "{depth} {interp}: {} vs {}",
                        read(a),
                        read(b)
                    );
                }
            }
        }
    }
}
