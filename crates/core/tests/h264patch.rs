//! `h264patch.bin` holds what the original C++ `PatchH264NoReorder` answered
//! (real encoder output and damaged copies of it), recorded before it was
//! replaced: `u16 length, input, u16 length, output`, output empty = unchanged.

use phonecam_core::h264patch::no_reorder;

#[test]
fn same_answers_as_the_original() {
    let mut rest = &include_bytes!("h264patch.bin")[..];
    let mut take = || {
        let (len, tail) = rest.split_first_chunk::<2>()?;
        let (data, tail) = tail.split_at(u16::from_le_bytes(*len) as usize);
        rest = tail;
        Some(data)
    };
    let (mut cases, mut patched) = (0, 0);
    while let (Some(input), Some(expected)) = (take(), take()) {
        assert_eq!(
            no_reorder(input).unwrap_or_default(),
            expected,
            "case {cases}: {input:02x?}"
        );
        cases += 1;
        patched += usize::from(!expected.is_empty());
    }
    assert!(
        cases > 300 && patched > 100,
        "{cases} cases, {patched} patched"
    );
}
