#![allow(clippy::expect_used)]
use corvette_domain::BoundingBox;
use corvette_inference::{Decoder, Output};
use corvette_tracking::Masks;

const LABELS: &[&str] = &["person", "car"];
fn decoder() -> Decoder<'static> {
    Decoder::new((200, 80), LABELS, &[(1, "van")], 0.4, 0.5).expect("decoder")
}

// @REQ-DET-004
#[test]
fn exports_agree_on_asymmetric_full_frame_and_use_overridden_mask_label() {
    let masks: Masks = serde_json::from_str(
        r#"{"drive":{"object_label":"van","points":[[0,0],[1,0],[1,1],[0,1]]}}"#,
    )
    .expect("mask");
    let mut decoder = decoder();
    let expected = BoundingBox::new(0.25, 0.125, 0.75, 0.625).expect("box");
    let ssd = [[0.125, 0.25, 0.625, 0.75], [0.; 4]];
    for (output, score) in [
        (
            Output::SsdMobileDet {
                boxes: &ssd,
                classes: &[1., 0.],
                scores: &[0.6, 1.],
                count: 1,
            },
            0.6,
        ),
        (
            Output::YoloV4V7 {
                rows: 2,
                data: &[
                    1., 2., 1., 1., 1., 0.1, 0.1, 100., 30., 100., 40., 0.75, 0.2, 0.8,
                ],
            },
            0.6,
        ),
        (
            Output::YoloV8V9 {
                rows: 2,
                data: &[1., 100., 2., 30., 1., 100., 1., 40., 0.1, 0.2, 0.1, 0.6],
            },
            0.6,
        ),
        (Output::YoloNas(&[[0., 50., 10., 150., 50., 0.6, 1.]]), 0.6),
        (
            Output::Dfine {
                classes: &[1.],
                boxes: &[[50., 10., 150., 50.]],
                scores: &[0.6],
            },
            0.6,
        ),
        (
            Output::RfDetr {
                boxes: &[[0.5, 0.375, 0.5, 0.5]],
                logits: &[999., 998., 1000.],
            },
            0.66524094,
        ),
    ] {
        let found = decoder.decode(output).expect("valid shape");
        assert_eq!(found.len(), 1, "{output:?}");
        let d = &found[0];
        assert_eq!((d.class_id, d.label, d.bbox), (1, "van", expected));
        assert!((d.confidence - score).abs() < 1e-6);
        assert!(masks.rejects(d.label, d.bbox));
        assert!(!masks.rejects("car", d.bbox));
    }
}

// @REQ-DET-004
#[test]
fn nms_is_class_aware_inclusive_at_score_and_strict_at_iou_threshold() {
    let mut decoder = decoder();
    let out = decoder
        .decode(Output::YoloNas(&[
            [0., 0., 0., 100., 80., 0.6, 0.],
            [0., 0., 0., 100., 80., 0.9, 1.],
            [0., 0., 0., 100., 80., 1., 0.],
            [0., 0., 0., 50., 80., 0.4, 0.],
            [0., 0., 0., 51., 80., 0.5, 0.],
            [0., 100., 0., 200., 80., 0.399, 1.],
            [0., 150., 0., 220., 90., 0.9, 1.],
        ]))
        .expect("nms");
    assert_eq!(
        out.iter()
            .map(|d| (d.label, d.confidence))
            .collect::<Vec<_>>(),
        [("person", 1.), ("van", 0.9), ("van", 0.9), ("person", 0.4)]
    );
    assert_eq!(
        out[2].bbox,
        BoundingBox::new(0.75, 0., 1., 1.).expect("clipped")
    );
    assert!(
        decoder
            .decode(Output::YoloNas(&[]))
            .expect("empty")
            .is_empty()
    );
}

// @REQ-DET-004
#[test]
fn malformed_rows_do_not_change_valid_neighbors() {
    let mut decoder = decoder();
    let rows = [
        [0., 0., 0., 100., 80., 0.5, 0.],
        [0., 0., 0., 100., 80., 1., -1.],
        [0., 0., 0., 100., 80., 1., 0.5],
        [0., 0., 0., 100., 80., 1., 2.],
        [0., 0., 0., 100., 80., 1., f32::NAN],
        [1., 0., 0., 100., 80., 1., 0.],
        [0., 0., 0., 100., 80., 1.01, 0.],
        [0., 0., 0., 100., 80., f32::NAN, 0.],
        [0., 0., 0., f32::INFINITY, 80., 1., 0.],
        [0., 0., 0., 100., f32::NAN, 1., 0.],
        [0., 100., 0., 100., 80., 1., 0.],
        [0., 0., 80., 100., 70., 1., 0.],
    ];
    let out = decoder.decode(Output::YoloNas(&rows)).expect("rows");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].confidence, 0.5);
    for output in [
        Output::YoloV4V7 {
            rows: 1,
            data: &[1., 1., 2., 2., 1.1, 0.5, 0.3],
        },
        Output::YoloV4V7 {
            rows: 1,
            data: &[1., 1., 2., 2., 0.5, 1.1, 0.3],
        },
        Output::YoloV8V9 {
            rows: 1,
            data: &[1., 1., 2., 2., 0.8, f32::NAN],
        },
        Output::RfDetr {
            boxes: &[[0.5; 4]],
            logits: &[100., 20., 30.],
        },
        Output::RfDetr {
            boxes: &[[0.5; 4]],
            logits: &[f32::NEG_INFINITY, 2., 3.],
        },
    ] {
        assert!(
            decoder.decode(output).expect("row").is_empty(),
            "{output:?}"
        );
    }
}

// @REQ-DET-004
#[test]
fn shapes_and_configuration_are_checked_before_decoding() {
    for labels in [
        &[][..],
        &[" "],
        &["dog\ncat"],
        &[&"x".repeat(129)],
        &vec!["cat"; 1025],
    ] {
        assert!(Decoder::new((200, 80), labels, &[], 0., 1.).is_err());
    }
    for overrides in [&[(0, " ")][..], &[(2, "van")], &[(1, "van"), (1, "bus")]] {
        assert!(Decoder::new((200, 80), LABELS, overrides, 0., 1.).is_err());
    }
    for (size, score, iou) in [
        ((0, 80), 0., 1.),
        ((200, 80), 1.01, 1.),
        ((200, 80), 0., f32::NAN),
    ] {
        assert!(Decoder::new(size, LABELS, &[], score, iou).is_err());
    }
    let mut d = Decoder::new((200, 80), LABELS, &[], 0., 1.).expect("limits");
    for output in [
        Output::SsdMobileDet {
            boxes: &[[0.; 4]],
            classes: &[],
            scores: &[1.],
            count: 0,
        },
        Output::SsdMobileDet {
            boxes: &[[0.; 4]],
            classes: &[0.],
            scores: &[],
            count: 0,
        },
        Output::SsdMobileDet {
            boxes: &[],
            classes: &[],
            scores: &[],
            count: 1,
        },
        Output::Dfine {
            classes: &[0.],
            boxes: &[],
            scores: &[],
        },
        Output::Dfine {
            classes: &[],
            boxes: &[],
            scores: &[0.],
        },
        Output::RfDetr {
            boxes: &[[0.; 4]],
            logits: &[1., 2.],
        },
        Output::YoloV8V9 {
            rows: usize::MAX,
            data: &[],
        },
        Output::YoloV8V9 {
            rows: 2,
            data: &[1.; 11],
        },
        Output::YoloV4V7 {
            rows: 2,
            data: &[1.; 13],
        },
        Output::YoloNas(&vec![[0.; 7]; 32769]),
    ] {
        assert!(d.decode(output).is_err());
    }
}

// @REQ-DET-004
#[test]
fn bounded_top_k_keeps_late_winners_and_breaks_ties_by_row() {
    let mut d = decoder();
    let mut rows = vec![[0., 0., 0., 1., 1., 0.6, 0.]; 32768];
    for (i, row) in rows[..256].iter_mut().enumerate() {
        let x = (i % 100) as f32;
        let y = (i / 100) as f32;
        *row = [0., x, y, x + 1., y + 1., 0.6, 0.];
    }
    rows[32767] = [0., 0., 0., 200., 80., 1., 1.];
    let out = d.decode(Output::YoloNas(&rows)).expect("max rows");
    assert_eq!(out.len(), 256);
    assert_eq!(out[0].label, "van");
    assert_eq!(
        out[255].bbox,
        BoundingBox::new(54. / 200., 2. / 80., 55. / 200., 3. / 80.).expect("last")
    );
}

// @REQ-DET-004
#[test]
fn score_ties_use_the_first_class_and_ssd_accepts_full_capacity() {
    let mut decoder = decoder();
    for output in [
        Output::YoloV8V9 {
            rows: 1,
            data: &[100., 40., 200., 80., 0.5, 0.5],
        },
        Output::SsdMobileDet {
            boxes: &[[0., 0., 1., 1.]],
            classes: &[0.],
            scores: &[0.5],
            count: 1,
        },
    ] {
        let out = decoder.decode(output).expect("one row");
        assert_eq!(out.len(), 1);
        assert_eq!(
            (out[0].class_id, out[0].label, out[0].confidence),
            (0, "person", 0.5)
        );
    }
}

// @REQ-DET-004
#[test]
fn iou_is_symmetric_and_stable_for_small_detections() {
    let a = BoundingBox::new(0., 0., 0.75, 0.5).expect("a");
    let b = BoundingBox::new(0.25, 0.25, 1., 1.).expect("b");
    assert_eq!(a.iou(&b), 2. / 13.);
    assert_eq!(b.iou(&a), a.iou(&b));
    let tiny = BoundingBox::new(0., 0., 1e-30, 1e-30).expect("tiny");
    assert_eq!(tiny.iou(&tiny), 1.);
}

// @REQ-DET-004
#[test]
fn raw_ssd_matches_litert_person_and_tie_before_corvette_nms() {
    // See README for model, image and reproduction. Three original rows,
    // retaining only background, person and tie probability columns.
    let raw = Output::SsdAnchors {
        offsets: &[
            [0.0865558, 0.0865558, 1.4714487, 1.731116],
            [0.0865558, 0., 1.9042276, -1.5580044],
            [-0.432779, 0.2596674, -1.8176718, -0.2596674],
        ],
        anchors: &[
            [0.49688566, 0.49688566, 0.7227428, 0.7227428],
            [0.49688566, 0.49688566, 0.6711183, 1.3422366],
            [0.8130856, 0.49688566, 0.28393465, 0.14196733],
        ],
        scores: &[
            0.0078125, 0.6953125, 0.05078125, 0.0078125, 0.66796875, 0.04296875, 0.00390625,
            0.08203125, 0.52734375,
        ],
    };
    let make = |iou| {
        Decoder::new((300, 300), &["person", "tie"], &[(1, "necktie")], 0.5, iou).expect("decoder")
    };
    let mut all = make(1.);
    let rows = all.decode(raw).expect("raw SSD");
    assert_eq!(rows.len(), 3);
    for (d, (id, label, score, expected)) in rows.iter().zip([
        (0, "person", 0.6953125, [0., 0.01811856, 1., 0.98816425]),
        (
            0,
            "person",
            0.66796875,
            [0.00544333, 0.0115965, 0.988328, 0.9937926],
        ),
        (
            1,
            "necktie",
            0.52734375,
            [0.43318075, 0.70209974, 0.5679634, 0.8994953],
        ),
    ]) {
        assert_eq!((d.class_id, d.label, d.confidence), (id, label, score));
        for (edge, reference) in d.bbox.edges().into_iter().zip(expected) {
            assert!((edge - reference).abs() < 1e-6, "{edge} vs {reference}");
        }
    }
    let mut nms = make(0.5);
    let kept = nms.decode(raw).expect("nms");
    assert_eq!(kept.len(), 2);
    assert_eq!((kept[0].bbox, kept[1].bbox), (rows[0].bbox, rows[2].bbox));
}

// @REQ-DET-004
#[test]
fn raw_ssd_checks_parallel_rows_and_background_stride() {
    let mut d = decoder();
    let one = [[0.5; 4]];
    for (offsets, anchors, scores) in [
        (&one[..], &[][..], &[1.; 3][..]),
        (&[][..], &one[..], &[][..]),
        (&one[..], &one[..], &[1.; 2][..]),
        (&one[..], &one[..], &[1.; 4][..]),
    ] {
        assert!(
            d.decode(Output::SsdAnchors {
                offsets,
                anchors,
                scores
            })
            .is_err()
        );
    }
}

// @REQ-DET-004
#[test]
fn raw_ssd_drops_invalid_rows_and_never_ranks_background() {
    let mut d = decoder();
    let mut offsets = [[0.; 4]; 6];
    offsets[1][3] = 500.; // width overflows after exponentiation
    let mut anchors = [[0.5; 4]; 6];
    anchors[0][2] = -0.5;
    let scores = [
        [1., 1., 0.],
        [1., 1., 0.],
        [f32::NAN, 1., 0.],
        [1., 1., -0.1],
        [1., 0., 0.],
        [1., 0.4, 0.4], // tie at the inclusive floor
    ];
    let rows = d
        .decode(Output::SsdAnchors {
            offsets: &offsets,
            anchors: &anchors,
            scores: scores.as_flattened(),
        })
        .expect("valid layout");
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].label, rows[0].confidence), ("person", 0.4));
    assert_eq!(rows[0].bbox.edges(), [0.25, 0.25, 0.75, 0.75]);
}
