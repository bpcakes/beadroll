/// The choices of one schedule. Every choice is a number whose zero is the quiet one, so that a
/// failing tape shrinks towards few commands and few faults.
pub(super) struct Tape {
    choices: Vec<u32>,
    at: usize,
    more: Option<fastrand::Rng>,
}

impl Tape {
    pub(super) fn seeded(seed: u64) -> Self {
        Self {
            choices: Vec::new(),
            at: 0,
            more: Some(fastrand::Rng::with_seed(seed)),
        }
    }

    pub(super) fn replayed(choices: &[u32]) -> Self {
        Self {
            choices: choices.to_vec(),
            at: 0,
            more: None,
        }
    }

    pub(super) fn into_choices(self) -> Vec<u32> {
        self.choices
    }

    /// Whether a replayed tape has no choice left. Another would be zero.
    pub(super) fn is_over(&self) -> bool {
        self.more.is_none() && self.at == self.choices.len()
    }

    fn next(&mut self) -> u32 {
        if self.at == self.choices.len() {
            let Some(rng) = &mut self.more else {
                return 0;
            };
            self.choices.push(rng.u32(..));
        }
        self.at += 1;
        self.choices[self.at - 1]
    }

    pub(super) fn below(&mut self, n: usize) -> usize {
        ((u64::from(self.next()) * n as u64) >> 32) as usize
    }

    pub(super) fn once_in(&mut self, n: u32) -> bool {
        self.next() > u32::MAX - u32::MAX / n
    }
}

/// The smallest tape found that still `fails`, by leaving out and zeroing ever shorter spans.
pub(super) fn shrink(mut choices: Vec<u32>, fails: impl Fn(&[u32]) -> bool) -> Vec<u32> {
    loop {
        let before = choices.clone();
        let mut size = choices.len();
        while size > 0 {
            let mut at = 0;
            while at < choices.len() {
                let end = (at + size).min(choices.len());
                let mut without = choices.clone();
                without.drain(at..end);
                if fails(&without) {
                    choices = without;
                    continue;
                }
                let mut quiet = choices.clone();
                quiet[at..end].fill(0);
                if quiet != choices && fails(&quiet) {
                    choices = quiet;
                }
                at = end;
            }
            size /= 2;
        }
        if choices == before {
            return choices;
        }
    }
}
