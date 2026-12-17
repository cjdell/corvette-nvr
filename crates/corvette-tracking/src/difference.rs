use fearless_simd::{Level, dispatch, prelude::*};

#[inline(always)]
fn vectors<S: Simd>(simd: S, a: &[u8], b: &[u8], dst: &mut [u8]) -> usize {
    let lanes = S::u8s::LEN;
    let mut a = a.chunks_exact(lanes);
    let mut b = b.chunks_exact(lanes);
    let mut dst = dst.chunks_exact_mut(lanes);
    for ((x, y), v) in a.by_ref().zip(b.by_ref()).zip(dst.by_ref()) {
        let x = S::u8s::from_slice(simd, x);
        let y = S::u8s::from_slice(simd, y);
        (x.max(y) - x.min(y)).store_slice(v);
    }
    scalar(a.remainder(), b.remainder(), dst.into_remainder());
    lanes
}

fn scalar(a: &[u8], b: &[u8], dst: &mut [u8]) {
    for ((&x, &y), v) in a.iter().zip(b).zip(dst) {
        *v = x.abs_diff(y);
    }
}

pub(super) fn write(a: &[u8], b: &[u8], dst: &mut [u8], baseline: bool) -> usize {
    if baseline {
        scalar(a, b, dst);
        return 1;
    }
    dispatch!(Level::new(), simd => vectors(simd, a, b, dst))
}

fn mask_scalar(values: &mut [u8], keep: &[u8]) {
    for (v, m) in values.iter_mut().zip(keep) {
        *v &= m;
    }
}
#[inline(always)]
fn mask_vectors<S: Simd>(simd: S, values: &mut [u8], keep: &[u8]) {
    let mut dst = values.chunks_exact_mut(S::u8s::LEN);
    let mut src = keep.chunks_exact(S::u8s::LEN);
    for (v, m) in dst.by_ref().zip(src.by_ref()) {
        (S::u8s::from_slice(simd, v) & S::u8s::from_slice(simd, m)).store_slice(v);
    }
    mask_scalar(dst.into_remainder(), src.remainder());
}
pub(super) fn mask(values: &mut [u8], keep: &[u8], baseline: bool) {
    if keep.is_empty() {
        return;
    }
    if baseline {
        return mask_scalar(values, keep);
    }
    dispatch!(Level::new(), simd => mask_vectors(simd, values, keep))
}

#[cfg(test)]
// @REQ-MOT-001
#[test]
fn all_byte_pairs_and_unaligned_tail_match_reference() {
    let mut a = Vec::new();
    let mut b = Vec::new();
    for x in 0..=255 {
        for y in 0..=255 {
            a.push(x);
            b.push(y);
        }
    }
    a.extend([254, 20, 7]);
    b.extend([3, 44, 7]);
    let mut reference = vec![0; a.len()];
    let mut native = reference.clone();
    assert_eq!(write(&a, &b, &mut reference, true), 1);
    write(&a, &b, &mut native, false);
    assert_eq!(native, reference);
    assert_eq!(native[65536..], [251, 24, 0]);
}
