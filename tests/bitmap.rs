use bitgranary::bitmap::{BLOCK_BITS, Bitmap, SPARSE_MAX};
use std::collections::BTreeSet;

#[test]
fn containers_cross_threshold_and_trailing_block_without_leaking_bits() {
    let mut bits = Bitmap::from_range(BLOCK_BITS + 3, 0..SPARSE_MAX as u32).unwrap();
    assert_eq!(bits.stats().sparse_blocks, 1);
    bits.insert(SPARSE_MAX as u32).unwrap();
    assert_eq!(bits.stats().dense_blocks, 1);
    bits.insert(BLOCK_BITS + 2).unwrap();
    assert_eq!(bits.stats().sparse_blocks, 1);
    bits.remove(SPARSE_MAX as u32).unwrap();
    assert_eq!(bits.stats().dense_blocks, 0);
    assert_eq!(bits.positions().last(), Some(BLOCK_BITS + 2));
    assert!(bits.insert(BLOCK_BITS + 3).is_err());
    assert!(!bits.contains(BLOCK_BITS + 3));
}

#[test]
fn set_algebra_matches_position_reference_across_chunk_kinds() {
    let max = BLOCK_BITS * 2 + 17;
    let left: BTreeSet<_> = (0..max)
        .filter(|pos| pos % 3 < 2 || *pos == max - 1)
        .collect();
    let right: BTreeSet<_> = (90..max)
        .filter(|pos| pos % 215 == 0 || pos / BLOCK_BITS == 1)
        .collect();
    let a = Bitmap::from_positions(max, left.iter().copied()).unwrap();
    let b = Bitmap::from_positions(max, right.iter().copied()).unwrap();
    assert_eq!(
        a.union(&b).unwrap().positions().collect::<Vec<_>>(),
        left.union(&right).copied().collect::<Vec<_>>()
    );
    assert_eq!(
        a.intersection(&b).unwrap().positions().collect::<Vec<_>>(),
        left.intersection(&right).copied().collect::<Vec<_>>()
    );
    assert_eq!(
        a.difference(&b).unwrap().positions().collect::<Vec<_>>(),
        left.difference(&right).copied().collect::<Vec<_>>()
    );
    assert_eq!(
        b.difference(&a).unwrap().positions().collect::<Vec<_>>(),
        right.difference(&left).copied().collect::<Vec<_>>()
    );
    assert!(a.intersects(&b).unwrap());
    assert!(a.union(&Bitmap::empty(1)).is_err());
    assert!(Bitmap::full(0).is_empty());
}
