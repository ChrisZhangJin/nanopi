use super::ListCursor as C;

#[test]
fn wraps_both_ways() {
    assert_eq!(C::new(0, 4).prev_wrap(), 3);
    assert_eq!(C::new(3, 4).next_wrap(), 0);
    assert_eq!(C::new(1, 4).prev_wrap(), 0);
    assert_eq!(C::new(1, 4).next_wrap(), 2);
    assert_eq!(C::new(0, 0).prev_wrap(), 0);
    assert_eq!(C::new(0, 0).next_wrap(), 0);
}

#[test]
fn up_and_down_stop_at_the_ends() {
    assert_eq!(C::new(0, 3).up(), 0);
    assert_eq!(C::new(2, 3).up(), 1);
    assert_eq!(C::new(9, 3).up(), 1, "out-of-range pos is clamped first");
    assert_eq!(C::new(2, 3).down(), 2);
    assert_eq!(C::new(0, 3).down(), 1);
    assert_eq!(C::new(0, 0).down(), 0);
    assert_eq!(C::new(0, 0).up(), 0);
}

#[test]
fn paging_and_clamp() {
    assert_eq!(C::new(5, 30).page_up(10), 0);
    assert_eq!(C::new(15, 30).page_up(10), 5);
    assert_eq!(C::new(25, 30).page_down(10), 29);
    assert_eq!(C::new(5, 30).page_down(10), 15);
    assert_eq!(C::new(7, 5).clamp(), 4);
    assert_eq!(C::new(2, 5).clamp(), 2);
    assert_eq!(C::new(3, 0).clamp(), 0);
    assert_eq!(C::new(0, 30).end(), 29);
    assert_eq!(C::new(0, 0).end(), 0);
}
