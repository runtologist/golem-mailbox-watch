//! Finds the next page of matching UIDs with a bounded number of commands, however large the
//! backlog or the gaps between UIDs are.
//!
//! Sequence positions have no gaps, so the page first captures the UIDs at batch-width position
//! steps and then searches by UID between them. Every searched range held at most `batch`
//! messages when it was captured; a later expunge only removes messages, and a later append gets
//! a UID above the scan's watermark. Positions are only used while they are stable: the server
//! may not report an expunge during an ordinary `FETCH` or between commands (RFC 3501 §7.4.1),
//! and nothing else is sent until every boundary is captured.

use mailbox_watch_types::MailboxError;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;

/// How many batch-width windows one page captures and searches at most.
pub const MAX_WINDOWS: u32 = 10;

/// The selected folder, as seen through ordinary `FETCH` and `UID SEARCH`.
pub trait UidIndex {
    /// The UIDs at the sequence `positions`, through one ordinary `FETCH (UID)`, as
    /// `(position, uid)` pairs. Fails if the server reports an expunge meanwhile.
    fn uids_at(&mut self, positions: &[u32]) -> Result<Vec<(u32, u32)>, MailboxError>;
    /// The matching UIDs in `range`. `since` is an IMAP `SINCE` date that the search adds.
    fn search(
        &mut self,
        range: RangeInclusive<u32>,
        since: Option<&str>,
    ) -> Result<Vec<u32>, MailboxError>;
}

#[derive(Debug, PartialEq)]
pub struct Page {
    /// At most `batch` matching UIDs, ascending.
    pub uids: Vec<u32>,
    /// Where the next page starts once these UIDs are delivered. Everything below it and not in
    /// `uids` was searched and does not match.
    pub next_uid: u32,
}

/// The next page of up to `batch` matching UIDs in `from..=last`, in a folder of `count`
/// messages. `count` must come from the last `EXAMINE`, and no command other than an ordinary
/// `FETCH` may have followed it.
pub fn page(
    index: &mut impl UidIndex,
    count: u32,
    from: u32,
    last: u32,
    since: Option<&str>,
    batch: u32,
) -> Result<Page, MailboxError> {
    let batch = batch.max(1);
    let exhausted = Page {
        uids: Vec::new(),
        next_uid: last.saturating_add(1),
    };
    if from > last {
        return Ok(Page {
            uids: Vec::new(),
            next_uid: from,
        });
    }
    if count == 0 {
        return Ok(exhausted);
    }

    // The first position whose UID is at least `from`; `count + 1` when there is none.
    let (mut lo, mut hi) = (1u64, count as u64 + 1);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if uid_at(index, mid as u32)? >= from {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    if lo > count as u64 {
        return Ok(exhausted);
    }
    let first = lo as u32;

    // Window `k` holds positions up to `first + k * batch - 1`, so at most `batch` messages.
    let mut ends: Vec<u32> = Vec::new();
    for k in 1..=MAX_WINDOWS as u64 {
        let end = (first as u64 + k * batch as u64 - 1).min(count as u64) as u32;
        if ends.last() != Some(&end) {
            ends.push(end);
        }
        if end == count {
            break;
        }
    }
    let mut positions = ends.clone();
    if positions[0] != first {
        positions.insert(0, first);
    }
    let captured = capture(index, &positions)?;
    let first_uid = captured[0];
    if first_uid < from {
        return Err(inconsistent(format!(
            "position {first} has UID {first_uid} below {from}"
        )));
    }
    if first_uid > last {
        return Ok(exhausted);
    }
    let end_uids = &captured[captured.len() - ends.len()..];

    let mut start = from;
    for (position, endpoint) in ends.iter().zip(end_uids) {
        // Nothing existing lies past the captured tail below the watermark.
        let end = if *endpoint >= last || *position == count {
            last
        } else {
            *endpoint
        };
        let found = checked(index.search(start..=end, since)?, start..=end, batch)?;
        start = end.saturating_add(1);
        if !found.is_empty() || end == last {
            return Ok(Page {
                uids: found,
                next_uid: start,
            });
        }
    }
    Ok(Page {
        uids: Vec::new(),
        next_uid: start,
    })
}

fn uid_at(index: &mut impl UidIndex, position: u32) -> Result<u32, MailboxError> {
    Ok(capture(index, &[position])?[0])
}

/// The UIDs at `positions` (ascending), each answered exactly once and strictly ascending.
fn capture(index: &mut impl UidIndex, positions: &[u32]) -> Result<Vec<u32>, MailboxError> {
    let mut answers = BTreeMap::new();
    for (position, uid) in index.uids_at(positions)? {
        if !positions.contains(&position) {
            continue;
        }
        if answers
            .insert(position, uid)
            .is_some_and(|other| other != uid)
        {
            return Err(inconsistent(format!("position {position} has two UIDs")));
        }
    }
    let mut uids = Vec::with_capacity(positions.len());
    for position in positions {
        let uid = *answers
            .get(position)
            .ok_or_else(|| inconsistent(format!("no UID for position {position}")))?;
        if uids.last().is_some_and(|previous| *previous >= uid) {
            return Err(inconsistent(format!(
                "UID {uid} at position {position} is not above the previous position's"
            )));
        }
        uids.push(uid);
    }
    Ok(uids)
}

/// The search result, ascending and unique. A UID outside `range`, or more than `batch` of
/// them, means the server's answer contradicts the captured boundaries.
fn checked(
    mut uids: Vec<u32>,
    range: RangeInclusive<u32>,
    batch: u32,
) -> Result<Vec<u32>, MailboxError> {
    uids.sort_unstable();
    uids.dedup();
    if uids.len() > batch as usize {
        return Err(inconsistent(format!(
            "search of {}:{} returned {} UIDs, more than the {batch} it can hold",
            range.start(),
            range.end(),
            uids.len()
        )));
    }
    if let Some(uid) = uids.iter().find(|uid| !range.contains(uid)) {
        return Err(inconsistent(format!(
            "search of {}:{} returned UID {uid}",
            range.start(),
            range.end()
        )));
    }
    Ok(uids)
}

fn inconsistent(detail: String) -> MailboxError {
    MailboxError::Protocol {
        detail: format!("inconsistent folder view: {detail}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of messages by UID, ascending; `matching` is what the search filter accepts.
    struct Fake {
        uids: Vec<u32>,
        matching: Box<dyn Fn(u32) -> bool>,
        fetches: u32,
        searches: Vec<RangeInclusive<u32>>,
    }

    impl Fake {
        fn new(uids: &[u32]) -> Self {
            Fake {
                uids: uids.to_vec(),
                matching: Box::new(|_| true),
                fetches: 0,
                searches: Vec::new(),
            }
        }

        fn commands(&self) -> usize {
            self.fetches as usize + self.searches.len()
        }
    }

    impl UidIndex for Fake {
        fn uids_at(&mut self, positions: &[u32]) -> Result<Vec<(u32, u32)>, MailboxError> {
            self.fetches += 1;
            Ok(positions
                .iter()
                .map(|p| (*p, self.uids[*p as usize - 1]))
                .collect())
        }

        fn search(
            &mut self,
            range: RangeInclusive<u32>,
            _: Option<&str>,
        ) -> Result<Vec<u32>, MailboxError> {
            assert!(range.start() <= range.end(), "reversed range {range:?}");
            self.searches.push(range.clone());
            Ok(self
                .uids
                .iter()
                .copied()
                .filter(|uid| range.contains(uid) && (self.matching)(*uid))
                .collect())
        }
    }

    fn run(fake: &mut Fake, from: u32, last: u32, batch: u32) -> Page {
        let count = fake.uids.len() as u32;
        page(fake, count, from, last, None, batch).unwrap()
    }

    /// Pages through `from..=last` like the watch does and returns every page's UIDs.
    fn drain(fake: &mut Fake, from: u32, last: u32, batch: u32) -> Vec<Vec<u32>> {
        let mut pages = Vec::new();
        let mut next = from;
        while next <= last {
            let page = run(fake, next, last, batch);
            assert!(page.next_uid > next, "no progress at {next}");
            assert!(page.uids.len() <= batch as usize);
            if !page.uids.is_empty() {
                pages.push(page.uids);
            }
            next = page.next_uid;
        }
        pages
    }

    #[test]
    fn huge_uid_gaps_cost_one_window_per_batch() {
        let mut fake = Fake::new(&[10, 11, 1_000_000, 2_000_000, 3_000_000]);
        let page = run(&mut fake, 12, 3_000_000, 2);
        assert_eq!(page.uids, [1_000_000, 2_000_000]);
        assert_eq!(page.next_uid, 2_000_001);
        assert_eq!(fake.searches, vec![(12..=2_000_000)]);
        assert_eq!(drain(&mut fake, 2_000_001, 3_000_000, 2), [vec![3_000_000]]);
    }

    #[test]
    fn every_match_is_delivered_once_in_order() {
        let uids: Vec<u32> = (1..=40)
            .filter(|u| !(3..=37).contains(u) && u % 7 != 0)
            .collect();
        for batch in [1, 2, 3, 50] {
            for from in [1, 2, 3, 38, 39] {
                let mut fake = Fake::new(&uids);
                fake.matching = Box::new(|uid| uid % 3 != 0);
                let expected: Vec<u32> = uids
                    .iter()
                    .copied()
                    .filter(|u| *u >= from && u % 3 != 0)
                    .collect();
                let pages = drain(&mut fake, from, 40, batch);
                assert_eq!(pages.concat(), expected, "batch {batch} from {from}");
            }
        }
    }

    #[test]
    fn a_page_needs_logarithmic_probes_and_at_most_the_window_budget() {
        let uids: Vec<u32> = (1..=1_000_000).collect();
        let mut fake = Fake::new(&uids);
        fake.matching = Box::new(|_| false);
        let page = run(&mut fake, 500_001, 1_000_000, 50);
        assert!(page.uids.is_empty());
        assert_eq!(page.next_uid, 500_001 + 10 * 50);
        assert_eq!(fake.searches.len(), MAX_WINDOWS as usize);
        assert!(fake.fetches <= 21, "{} fetches", fake.fetches);
        assert!(fake.commands() <= 32 + 1 + MAX_WINDOWS as usize);
    }

    #[test]
    fn exhausted_and_empty_ranges_end_without_reversed_searches() {
        let mut fake = Fake::new(&[]);
        assert_eq!(run(&mut fake, 1, 9, 2).next_uid, 10);
        assert_eq!(fake.commands(), 0);
        let mut fake = Fake::new(&[1, 2, 3]);
        assert_eq!(run(&mut fake, 4, 3, 2).next_uid, 4);
        assert_eq!(
            run(&mut fake, 4, 9, 2),
            Page {
                uids: vec![],
                next_uid: 10
            }
        );
        // UIDs above the watermark arrived after the scan began.
        let mut fake = Fake::new(&[1, 20]);
        assert_eq!(
            run(&mut fake, 2, 9, 2),
            Page {
                uids: vec![],
                next_uid: 10
            }
        );
        assert!(fake.searches.is_empty());
    }

    #[test]
    fn the_last_window_ends_at_the_watermark() {
        // The search covers 3..=9 although the last message is UID 5.
        let mut fake = Fake::new(&[1, 2, 5]);
        let page = run(&mut fake, 3, 9, 4);
        assert_eq!(
            page,
            Page {
                uids: vec![5],
                next_uid: 10
            }
        );
        assert_eq!(fake.searches, vec![(3..=9)]);
    }

    #[test]
    fn a_window_end_above_the_watermark_is_clamped_to_it() {
        // UIDs 10 and 11 arrived after the watermark 5 was fixed.
        let mut fake = Fake::new(&[1, 2, 3, 10, 11]);
        assert_eq!(
            run(&mut fake, 3, 5, 2),
            Page {
                uids: vec![3],
                next_uid: 6
            }
        );
        assert_eq!(fake.searches, vec![(3..=5)]);
    }

    #[test]
    fn inconsistent_answers_are_errors() {
        struct Rogue(Vec<(u32, u32)>, Vec<u32>);
        impl UidIndex for Rogue {
            fn uids_at(&mut self, positions: &[u32]) -> Result<Vec<(u32, u32)>, MailboxError> {
                Ok(self
                    .0
                    .iter()
                    .copied()
                    .filter(|(p, _)| positions.contains(p))
                    .collect())
            }
            fn search(
                &mut self,
                _: RangeInclusive<u32>,
                _: Option<&str>,
            ) -> Result<Vec<u32>, MailboxError> {
                Ok(self.1.clone())
            }
        }
        let fails = |mut rogue: Rogue| {
            matches!(
                page(&mut rogue, 3, 1, 9, None, 2),
                Err(MailboxError::Protocol { .. })
            )
        };
        let ok = vec![(1, 1), (2, 2), (3, 3)];
        assert!(!fails(Rogue(ok.clone(), vec![1, 2])));
        assert!(
            fails(Rogue(vec![(1, 1), (3, 3)], vec![])),
            "missing position"
        );
        assert!(
            fails(Rogue(vec![(1, 1), (1, 4), (2, 2), (3, 3)], vec![])),
            "conflict"
        );
        assert!(
            fails(Rogue(vec![(1, 1), (2, 3), (3, 3)], vec![])),
            "not ascending"
        );
        let wide = vec![(1, 1), (2, 5), (3, 9)];
        assert!(fails(Rogue(wide, vec![1, 3, 5])), "more than a batch");
        assert!(fails(Rogue(ok.clone(), vec![1, 12])), "outside the range");
        let found = page(&mut Rogue(ok, vec![2, 1, 2]), 3, 1, 9, None, 3).unwrap();
        assert_eq!(found.uids, [1, 2], "sorted and deduplicated");
    }
}
