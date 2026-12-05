use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use crate::key;
use crate::work::{Work, tally};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Number(String);

impl Number {
    fn next(&self) -> Number {
        Number(key::next_number(&self.0))
    }
}

impl Ord for Number {
    fn cmp(&self, other: &Number) -> Ordering {
        (self.0.len().cmp(&other.0.len())).then_with(|| self.0.cmp(&other.0))
    }
}

impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Number) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Runs {
    stems: HashMap<String, BTreeMap<Number, Number>>,
}

impl Runs {
    pub(crate) fn free(
        &mut self,
        stem: &str,
        digits: &str,
        claimed: impl Fn(&str) -> bool,
    ) -> String {
        let mut number = self.skip(stem, Number(key::counted_from(digits).to_owned()));
        loop {
            let candidate = format!("{stem}.{}", number.0);
            if !claimed(&candidate) {
                return candidate;
            }
            number = self.learn(stem, number);
        }
    }

    fn skip(&self, stem: &str, number: Number) -> Number {
        tally(Work::Key, 1);
        let run = (self.stems.get(stem)).and_then(|runs| runs.range(..=&number).next_back());
        match run {
            Some((_, end)) if number < *end => {
                #[cfg(test)]
                used::count(|used| used.skipped += 1);
                end.clone()
            }
            _ => number,
        }
    }

    fn learn(&mut self, stem: &str, number: Number) -> Number {
        tally(Work::Key, 1);
        if !self.stems.contains_key(stem) {
            self.stems.insert(stem.to_owned(), BTreeMap::new());
        }
        let after = number.next();
        let Some(runs) = self.stems.get_mut(stem) else {
            return after;
        };
        let start = match runs.range(..=&number).next_back() {
            Some((_, end)) if number < *end => return end.clone(),
            Some((start, end)) if *end == number => start.clone(),
            _ => number,
        };
        let end = runs.remove(&after).unwrap_or(after);
        runs.insert(start, end.clone());
        end
    }

    pub(crate) fn forget(&mut self, key: &str) {
        let Some((stem, digits)) = key::split_number(key) else {
            return;
        };
        let Some(runs) = self.stems.get_mut(stem) else {
            return;
        };
        if key::counted_from(digits) != digits {
            return;
        }
        let number = Number(digits.to_owned());
        let run = runs.range(..=&number).next_back();
        let Some((start, end)) = run.filter(|(_, end)| number < **end) else {
            return;
        };
        tally(Work::Key, 1);
        #[cfg(test)]
        used::count(|used| used.split += 1);
        let (start, end) = (start.clone(), end.clone());
        let after = number.next();
        if start == number {
            runs.remove(&start);
        } else {
            runs.insert(start, number);
        }
        if after < end {
            runs.insert(after, end);
        }
        if runs.is_empty() {
            self.stems.remove(stem);
        }
    }

    #[cfg(test)]
    pub(crate) fn listed(&self) -> Vec<RunEntry> {
        let mut listed: Vec<RunEntry> = (self.stems.iter())
            .flat_map(|(stem, runs)| {
                (runs.iter()).map(|(start, end)| RunEntry {
                    stem: stem.clone(),
                    start: start.0.clone(),
                    end: end.0.clone(),
                })
            })
            .collect();
        listed.sort_by(|a, b| {
            let number = |text: &str| Number(text.to_owned());
            (a.stem.cmp(&b.stem)).then_with(|| number(&a.start).cmp(&number(&b.start)))
        });
        listed
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunEntry {
    pub(crate) stem: String,
    pub(crate) start: String,
    pub(crate) end: String,
}

#[cfg(test)]
pub(crate) const CHECKED: usize = 512;

#[cfg(test)]
pub(super) fn agrees(state: &super::State, key: &str, uid: crate::id::EventId, free: Option<&str>) {
    let counted = std::cell::Cell::new(0_usize);
    let claimed = |candidate: &str| {
        counted.set(counted.get() + 1);
        counted.get() <= CHECKED
            && (state.by_key.contains_key(candidate) || state.awaiting.names(candidate))
    };
    let rule = key::free_key(key, &uid.to_string(), &claimed);
    if counted.get() <= CHECKED {
        assert_eq!(free, rule.as_deref(), "the key a copy of {key:?} takes");
        used::count(|used| used.compared += 1);
        return;
    }
    let number = |key: Option<&str>| {
        let (stem, digits) = key.and_then(key::split_number).unwrap_or_default();
        (stem.to_owned(), Number(digits.to_owned()))
    };
    let (taken, bound) = (number(free), number(rule.as_deref()));
    assert!(
        taken.0 == bound.0 && taken.1 >= bound.1,
        "a copy of {key:?} took {free:?}, which is not past {rule:?}"
    );
}

#[cfg(test)]
pub(crate) mod used {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct Used {
        pub(crate) skipped: usize,
        pub(crate) split: usize,
        pub(crate) compared: usize,
    }

    thread_local! {
        static USED: Cell<Used> = const {
            Cell::new(Used { skipped: 0, split: 0, compared: 0 })
        };
    }

    pub(super) fn count(change: impl FnOnce(&mut Used)) {
        USED.with(|cell| {
            let mut used = cell.get();
            change(&mut used);
            cell.set(used);
        });
    }

    pub(crate) fn taken() -> Used {
        USED.with(Cell::take)
    }
}

#[cfg(test)]
mod tests;
