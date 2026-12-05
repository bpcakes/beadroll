#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Work {
    Edge,
    Relabel,
    Index,
    Waiting,
    Key,
    Probe,
    RecordDigest,
    JournalLine,
}

#[inline(always)]
pub(crate) fn tally(work: Work, n: usize) {
    #[cfg(test)]
    counter::add(work, n);
    #[cfg(not(test))]
    let _ = (work, n);
}

#[cfg(test)]
pub(crate) use counter::counted;

#[cfg(test)]
mod counter {
    use std::cell::Cell;

    use super::Work;

    const KINDS: usize = 8;

    thread_local! {
        static COUNTS: [Cell<usize>; KINDS] = const { [const { Cell::new(0) }; KINDS] };
    }

    fn slot(work: Work) -> usize {
        match work {
            Work::Edge => 0,
            Work::Relabel => 1,
            Work::Index => 2,
            Work::Waiting => 3,
            Work::Key => 4,
            Work::Probe => 5,
            Work::RecordDigest => 6,
            Work::JournalLine => 7,
        }
    }

    pub(super) fn add(work: Work, n: usize) {
        COUNTS.with(|counts| {
            let count = &counts[slot(work)];
            count.set(count.get().saturating_add(n));
        });
    }

    fn now() -> [usize; KINDS] {
        COUNTS.with(|counts| counts.each_ref().map(Cell::get))
    }

    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Counted([usize; KINDS]);

    impl Counted {
        pub(crate) fn of(self, work: Work) -> usize {
            self.0[slot(work)]
        }
    }

    pub(crate) fn counted<T>(call: impl FnOnce() -> T) -> (T, Counted) {
        let before = now();
        let answer = call();
        let after = now();
        (
            answer,
            Counted(std::array::from_fn(|at| after[at] - before[at])),
        )
    }
}

#[cfg(test)]
mod tests;
