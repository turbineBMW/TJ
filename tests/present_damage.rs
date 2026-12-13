// Exercise the exact helper copied into the patched renderer by scripts/cargo-wayland.
#[path = "../scripts/present_damage.rs"]
mod present_damage;
use present_damage::Frame;

fn frame(bounds: Vec<[f32; 4]>) -> Frame {
    Frame { revision: 1, size: [2844, 1762], bounds }
}

#[test]
fn moving_and_shrinking_indicators_cover_both_poses_separately() {
    let old = frame(vec![[12.25, 10.5, 34.5, 31.0], [2000.0, 1500.0, 2040.0, 1540.0]]);
    let new = frame(vec![[20.0, 12.0, 39.1, 29.0], [2010.0, 1510.0, 2030.0, 1530.0]]);
    let expected = vec![[10, 8, 32, 25], [1998, 1498, 44, 44]];
    assert_eq!(old.damage(&new).unwrap(), expected);
    assert_eq!(new.damage(&old).unwrap(), expected);
}

#[test]
fn clip_fractional_edges_after_padding() {
    let a = frame(vec![[-10.0, -5.0, 10.1, 20.5], [2840.9, 1760.1, 2850.0, 1769.0]]);
    assert_eq!(a.damage(&a).unwrap(), [[0, 0, 13, 23], [2838, 1758, 6, 4]]);
}

#[test]
fn changes_to_layout_or_surface_require_full_damage() {
    let a = frame(vec![[1.0, 2.0, 20.0, 30.0]]);
    let mut b = frame(a.bounds.clone());
    b.revision += 1;
    assert!(a.damage(&b).is_none());
    b.revision = a.revision;
    b.size[1] += 1;
    assert!(a.damage(&b).is_none());
    b.size = a.size;
    b.bounds.push(a.bounds[0]);
    assert!(a.damage(&b).is_none());
    b.revision = 0;
    assert!(b.damage(&b).is_none());
}

#[test]
fn one_invalid_footprint_forces_full_presentation_in_both_directions() {
    let good = [4.0, 8.0, 20.0, 22.0];
    let a = frame(vec![good; 2]);
    for bad in
        [[f32::NAN, 1.0, 4.0, 5.0], [1.0, 1.0, f32::INFINITY, 4.0], [1.0, 5.0, 10.0, 5.0], [40.0, 20.0, 10.0, 30.0]]
    {
        let b = frame(vec![good, bad]);
        assert!(a.damage(&b).is_none());
        assert!(b.damage(&a).is_none());
    }
    for b in [frame(vec![]), frame(vec![good; 65]), frame(vec![[-10.0, -10.0, -5.0, -5.0]])] {
        assert!(b.damage(&b).is_none());
    }
}
