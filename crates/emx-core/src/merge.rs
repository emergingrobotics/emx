//! Three-way merge of a buffer's unsaved edits with a change made to its
//! file on disk (DESIGN section 3). Line based, like `git merge-file`:
//! a region only one side changed takes that side; a region both sides
//! changed the same way is taken once; a region both changed differently
//! is kept whole from both sides between git-style conflict markers.
//! Runs on a worker: diffing texts of up to `in_memory_max` takes long
//! enough to stall the editor.

use std::ops::Range;
use std::time::{Duration, Instant};

use similar::{Algorithm, DiffTag};

/// Opens a conflict; the buffer's lines follow.
pub const CONFLICT_START: &[u8] = b"<<<<<<< buffer\n";
/// Separates the buffer's lines from the file's.
pub const CONFLICT_SEPARATOR: &[u8] = b"=======\n";
/// Closes a conflict, after the file's lines.
pub const CONFLICT_END: &[u8] = b">>>>>>> disk\n";

/// Past this, the diff gives up looking for the smallest edit script and
/// returns a correct but larger one.
const DIFF_DEADLINE: Duration = Duration::from_secs(2);

/// The merged text and the conflicts it marks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub bytes: Vec<u8>,
    /// Each conflict, from the start of its `<<<<<<<` line to the end of
    /// its `>>>>>>>` line, in order.
    pub conflicts: Vec<Range<u64>>,
}

/// The lines of `bytes`, each with its newline; the last one has none
/// when the text does not end in one.
fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    for newline in memchr::memchr_iter(b'\n', bytes) {
        lines.push(&bytes[start..=newline]);
        start = newline + 1;
    }
    if start < bytes.len() {
        lines.push(&bytes[start..]);
    }
    lines
}

/// One side's change: base lines `base` became the side's lines `side`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hunk {
    base: Range<usize>,
    side: Range<usize>,
}

/// The changes from `base` to `side`, touching runs joined into one.
/// Positions are counted from the operations' lengths, in order: the
/// indices `similar` reports alongside are not always consistent.
fn hunks(base: &[&[u8]], side: &[&[u8]]) -> Vec<Hunk> {
    let deadline = Instant::now() + DIFF_DEADLINE;
    let ops = similar::capture_diff_slices_deadline(Algorithm::Myers, base, side, Some(deadline));
    let mut hunks: Vec<Hunk> = Vec::new();
    let (mut at_base, mut at_side) = (0, 0);
    for op in ops {
        let (tag, base_range, side_range) = op.as_tag_tuple();
        let (base_len, side_len) = (base_range.len(), side_range.len());
        let base_range = at_base..at_base + base_len;
        let side_range = at_side..at_side + side_len;
        at_base += base_len;
        at_side += side_len;
        if tag == DiffTag::Equal {
            continue;
        }
        match hunks.last_mut() {
            Some(last)
                if last.base.end == base_range.start && last.side.end == side_range.start =>
            {
                last.base.end = base_range.end;
                last.side.end = side_range.end;
            }
            _ => hunks.push(Hunk {
                base: base_range,
                side: side_range,
            }),
        }
    }
    debug_assert_eq!((at_base, at_side), (base.len(), side.len()));
    hunks
}

/// The side's lines standing for base lines `region`, given the side's
/// hunks inside it: outside its hunks, a side has the base's lines.
fn side_range(hunks: &[Hunk], region: &Range<usize>) -> Option<Range<usize>> {
    let (first, last) = (hunks.first()?, hunks.last()?);
    Some(
        first.side.start - (first.base.start - region.start)
            ..last.side.end + (region.end - last.base.end),
    )
}

fn push_lines(out: &mut Vec<u8>, lines: &[&[u8]]) {
    for line in lines {
        out.extend_from_slice(line);
    }
}

/// Like `push_lines`, ending with a newline so a marker line can follow.
fn push_section(out: &mut Vec<u8>, lines: &[&[u8]]) {
    push_lines(out, lines);
    if out.last().is_some_and(|byte| *byte != b'\n') {
        out.push(b'\n');
    }
}

/// Merges `ours` (the buffer) and `theirs` (the file) against `base`, the
/// version both started from.
pub fn merge3(base: &[u8], ours: &[u8], theirs: &[u8]) -> Merged {
    if ours == base || ours == theirs {
        return Merged {
            bytes: theirs.to_vec(),
            conflicts: Vec::new(),
        };
    }
    if theirs == base {
        return Merged {
            bytes: ours.to_vec(),
            conflicts: Vec::new(),
        };
    }
    let base_lines = lines(base);
    let our_lines = lines(ours);
    let their_lines = lines(theirs);
    let ours_hunks = hunks(&base_lines, &our_lines);
    let theirs_hunks = hunks(&base_lines, &their_lines);
    let mut out = Vec::with_capacity(ours.len().max(theirs.len()));
    let mut conflicts = Vec::new();
    let (mut i, mut j) = (0, 0);
    let mut copied = 0;
    while i < ours_hunks.len() || j < theirs_hunks.len() {
        let start = match (ours_hunks.get(i), theirs_hunks.get(j)) {
            (Some(a), Some(b)) => a.base.start.min(b.base.start),
            (Some(a), None) => a.base.start,
            (None, Some(b)) => b.base.start,
            (None, None) => unreachable!("the loop runs while a hunk is left"),
        };
        push_lines(&mut out, &base_lines[copied..start]);
        // The region grows while a hunk of either side starts inside it or
        // right at its end: adjacent changes conflict, as in git.
        let (first_ours, first_theirs) = (i, j);
        let mut end = start;
        loop {
            let mut grew = false;
            if let Some(hunk) = ours_hunks.get(i)
                && hunk.base.start <= end
            {
                end = end.max(hunk.base.end);
                i += 1;
                grew = true;
            }
            if let Some(hunk) = theirs_hunks.get(j)
                && hunk.base.start <= end
            {
                end = end.max(hunk.base.end);
                j += 1;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        let region = start..end;
        let ours_region = side_range(&ours_hunks[first_ours..i], &region);
        let theirs_region = side_range(&theirs_hunks[first_theirs..j], &region);
        match (ours_region, theirs_region) {
            (Some(ours_range), None) => push_lines(&mut out, &our_lines[ours_range]),
            (None, Some(theirs_range)) => push_lines(&mut out, &their_lines[theirs_range]),
            (Some(ours_range), Some(theirs_range)) => {
                let mine = &our_lines[ours_range];
                let disk = &their_lines[theirs_range];
                if mine == disk {
                    push_lines(&mut out, mine);
                } else {
                    if out.last().is_some_and(|byte| *byte != b'\n') {
                        out.push(b'\n');
                    }
                    let conflict_start = out.len() as u64;
                    out.extend_from_slice(CONFLICT_START);
                    push_section(&mut out, mine);
                    out.extend_from_slice(CONFLICT_SEPARATOR);
                    push_section(&mut out, disk);
                    out.extend_from_slice(CONFLICT_END);
                    conflicts.push(conflict_start..out.len() as u64);
                }
            }
            (None, None) => unreachable!("a region holds at least one hunk"),
        }
        copied = end;
    }
    push_lines(&mut out, &base_lines[copied..]);
    Merged {
        bytes: out,
        conflicts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn merge(base: &str, ours: &str, theirs: &str) -> (String, usize) {
        let merged = merge3(base.as_bytes(), ours.as_bytes(), theirs.as_bytes());
        (
            String::from_utf8(merged.bytes).expect("utf-8 in, utf-8 out"),
            merged.conflicts.len(),
        )
    }

    #[test]
    fn one_side_unchanged_takes_the_other() {
        assert_eq!(merge("a\nb\n", "a\nb\n", "a\nB\n"), ("a\nB\n".into(), 0));
        assert_eq!(merge("a\nb\n", "A\nb\n", "a\nb\n"), ("A\nb\n".into(), 0));
    }

    #[test]
    fn separate_changes_merge_cleanly() {
        let base = "one\ntwo\nthree\nfour\nfive\n";
        let ours = "ONE\ntwo\nthree\nfour\nfive\n";
        let theirs = "one\ntwo\nthree\nfour\nFIVE\nsix\n";
        assert_eq!(
            merge(base, ours, theirs),
            ("ONE\ntwo\nthree\nfour\nFIVE\nsix\n".into(), 0)
        );
    }

    #[test]
    fn the_same_change_on_both_sides_is_taken_once() {
        let base = "a\nb\nc\nd\n";
        let ours = "a\nX\nc\nD\n";
        let theirs = "a\nX\nc\nd\n";
        assert_eq!(merge(base, ours, theirs), ("a\nX\nc\nD\n".into(), 0));
    }

    #[test]
    fn overlapping_changes_are_marked_like_git() {
        let base = "a\nb\nc\n";
        let ours = "a\nmine\nc\n";
        let theirs = "a\ntheirs\nc\n";
        assert_eq!(
            merge(base, ours, theirs),
            (
                "a\n<<<<<<< buffer\nmine\n=======\ntheirs\n>>>>>>> disk\nc\n".into(),
                1
            )
        );
    }

    #[test]
    fn conflict_ranges_span_the_markers() {
        let merged = merge3(b"a\nb\nc\n", b"a\nmine\nc\n", b"a\ntheirs\nc\n");
        assert_eq!(merged.conflicts.len(), 1);
        let range = merged.conflicts[0].clone();
        let span = &merged.bytes[range.start as usize..range.end as usize];
        assert!(span.starts_with(CONFLICT_START));
        assert!(span.ends_with(CONFLICT_END));
    }

    #[test]
    fn insertions_at_the_same_place_conflict() {
        let base = "a\nb\n";
        let ours = "a\nmine\nb\n";
        let theirs = "a\ntheirs\nb\n";
        assert_eq!(
            merge(base, ours, theirs),
            (
                "a\n<<<<<<< buffer\nmine\n=======\ntheirs\n>>>>>>> disk\nb\n".into(),
                1
            )
        );
    }

    #[test]
    fn a_missing_final_newline_does_not_join_a_marker() {
        let (merged, conflicts) = merge("a\nb", "a\nmine", "a\ntheirs");
        assert_eq!(conflicts, 1);
        assert_eq!(
            merged,
            "a\n<<<<<<< buffer\nmine\n=======\ntheirs\n>>>>>>> disk\n"
        );
    }

    #[test]
    fn conflicts_and_clean_hunks_mix() {
        let base = "1\n2\n3\n4\n5\n6\n7\n8\n";
        let ours = "1\nours\n3\n4\n5\n6\n7\n8\nend\n";
        let theirs = "top\n1\ntheirs\n3\n4\n5\n6\n7\n8\n";
        let (merged, conflicts) = merge(base, ours, theirs);
        assert_eq!(conflicts, 1);
        assert_eq!(
            merged,
            "top\n1\n<<<<<<< buffer\nours\n=======\ntheirs\n>>>>>>> disk\n3\n4\n5\n6\n7\n8\nend\n"
        );
    }

    fn text() -> impl Strategy<Value = String> {
        proptest::collection::vec(prop_oneof!["a\n", "b\n", "c\n", "d\n", "e"], 0..12)
            .prop_map(|lines| lines.concat())
    }

    proptest! {
        #[test]
        fn unchanged_sides_yield_the_other(base in text(), side in text()) {
            prop_assert_eq!(merge(&base, &base, &side), (side.clone(), 0));
            prop_assert_eq!(merge(&base, &side, &base), (side.clone(), 0));
            prop_assert_eq!(merge(&base, &side, &side), (side, 0));
        }

        #[test]
        fn without_conflicts_both_sides_changes_survive(
            base in text(), ours in text(), theirs in text()
        ) {
            let (merged, conflicts) = merge(&base, &ours, &theirs);
            let (swapped, swapped_conflicts) = merge(&base, &theirs, &ours);
            prop_assert_eq!(conflicts, swapped_conflicts);
            if conflicts == 0 {
                // Clean merges do not depend on which side is which.
                prop_assert_eq!(&merged, &swapped);
            }
        }

        #[test]
        fn the_buffers_side_keeps_every_line_the_user_added(
            base in text(), ours in text(), theirs in text()
        ) {
            // Taking the buffer's side of every conflict keeps every line
            // the user added.
            let (merged, _) = merge(&base, &ours, &theirs);
            let mut kept = String::new();
            let mut section = 0; // 0 outside, 1 ours, 2 theirs
            for line in merged.split_inclusive('\n') {
                match line.as_bytes() {
                    CONFLICT_START => section = 1,
                    CONFLICT_SEPARATOR => section = 2,
                    CONFLICT_END => section = 0,
                    _ if section != 2 => kept.push_str(line),
                    _ => {}
                }
            }
            let kept_lines: Vec<&str> = kept.lines().collect();
            let base_lines: Vec<&str> = base.lines().collect();
            for line in ours.lines() {
                if !base_lines.contains(&line) {
                    prop_assert!(kept_lines.contains(&line), "{line:?} lost from {merged:?}");
                }
            }
        }
    }
}
