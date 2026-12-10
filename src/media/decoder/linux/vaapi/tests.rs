use super::*;

#[test]
fn real_1080p_sps_crops_macroblock_padding() {
    let data = include_bytes!("../../fixtures/matrix/h264_1920x1080.annexb");
    let sps = AnnexBSplitter::new(data)
        .find(|nal| nal[0] & 31 == 7)
        .unwrap();
    let sps = Sps::parse(&parse_nal_unit(sps).unwrap().rbsp).unwrap();
    let stream = Stream::from_sps(&sps).unwrap();
    assert_eq!(stream.coded, (1920, 1088));
    assert_eq!(
        stream.visible,
        VisibleRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080
        }
    );
}

#[test]
fn crop_keeps_left_and_top_origin_and_rejects_invalid_sizes() {
    let mut crop = FrameCropping {
        left: 1,
        right: 2,
        top: 3,
        bottom: 4,
    };
    assert_eq!(
        visible_rect((64, 48), Some(&crop)).unwrap(),
        VisibleRect {
            x: 2,
            y: 6,
            width: 58,
            height: 34
        }
    );
    crop.right = u32::MAX;
    assert_eq!(
        visible_rect((64, 48), Some(&crop)),
        Err(DecodeError::InvalidInput)
    );
    crop.right = 31;
    assert_eq!(
        visible_rect((64, 48), Some(&crop)),
        Err(DecodeError::InvalidInput)
    );
}

#[test]
#[ignore = "requires a DRM render node with H.264 VA-API decoding"]
fn vaapi_canceled_parameter_au_does_not_replace_seed() {
    let small = include_bytes!("../../fixtures/h264.annexb");
    let large = include_bytes!("../../fixtures/h264_resize.annexb");
    let mut session = Session::open(256, 256, Bytes::from_static(&small[6..45])).unwrap();
    let cancel = AtomicBool::new(true);
    assert_eq!(
        session.decode(&large[6..46], &cancel).unwrap_err(),
        DecodeError::Closed
    );
    cancel.store(false, Ordering::Release);
    let frame = session.decode(&small[666..4647], &cancel).unwrap().unwrap();
    assert_eq!((frame.width, frame.height), (256, 256));

    assert!(session.decode(&large[6..46], &cancel).unwrap().is_none());
    session.reset();
    let frame = session.decode(&large[668..7794], &cancel).unwrap().unwrap();
    assert_eq!((frame.width, frame.height), (640, 360));
    assert!(
        session
            .decode(&large[7794..10915], &cancel)
            .unwrap()
            .is_some()
    );
    session.reset();
    assert_eq!(
        session.decode(&large[7794..10915], &cancel).unwrap_err(),
        DecodeError::NeedKeyframe
    );
}
