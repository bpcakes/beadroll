use beadroll_core::json::{Int, Object};

use crate::Json;

pub struct Draws(u64);

impl Draws {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn graph(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1))
    }

    fn bits(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.bits() >> 33) as usize % n.max(1)
    }

    pub fn unit(&mut self) -> f64 {
        (self.bits() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let index = (self.unit() * items.len() as f64) as usize;
        &items[index.min(items.len() - 1)]
    }
}

pub struct Rng(u64);

const AWKWARD: [char; 22] = [
    '"',
    '\\',
    '/',
    '\n',
    '\r',
    '\t',
    '\u{8}',
    '\u{c}',
    '\u{0}',
    '\u{1f}',
    '\u{7f}',
    '\u{80}',
    '\u{85}',
    '\u{a0}',
    '\u{2028}',
    '\u{2029}',
    '\u{e000}',
    '\u{f8ff}',
    '\u{feff}',
    '\u{fffd}',
    '\u{1f600}',
    '\u{10ffff}',
];

const EDGES: [f64; 13] = [
    0.0,
    -0.0,
    1e16,
    9_999_999_999_999_998.0,
    1e-4,
    f64::from_bits(1e-4f64.to_bits() - 1),
    5e-324,
    f64::MIN_POSITIVE,
    f64::MAX,
    f64::MIN,
    1.0,
    -2.5,
    123_456_789_012_345.62,
];

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn bits(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.bits() % n.max(1) as u64) as usize
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        (!items.is_empty()).then(|| &items[self.below(items.len())])
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.bits() % 100 < percent
    }

    pub fn char(&mut self) -> char {
        match self.below(4) {
            0 | 1 => char::from(b' ' + self.below(95) as u8),
            2 => AWKWARD[self.below(AWKWARD.len())],
            _ => loop {
                if let Some(c) = char::from_u32((self.bits() % 0x11_0000) as u32) {
                    break c;
                }
            },
        }
    }

    pub fn text(&mut self, most: usize) -> String {
        let length = self.below(most + 1);
        (0..length).map(|_| self.char()).collect()
    }

    pub fn int(&mut self) -> Int {
        match self.below(6) {
            0 => Int::from(i64::MIN),
            1 => Int::from(i64::MAX),
            2 => Int::from_u64(self.bits() >> self.below(64)),
            _ => Int::from(self.bits() as i64 >> self.below(64)),
        }
    }

    pub fn float(&mut self) -> f64 {
        match self.below(4) {
            0 => EDGES[self.below(EDGES.len())],
            1 => (self.bits() as i64 >> self.below(64)) as f64,
            _ => loop {
                let float = f64::from_bits(self.bits());
                if float.is_finite() {
                    break float;
                }
            },
        }
    }

    pub fn value(&mut self, depth: usize) -> Json {
        let kinds = if depth == 0 { 6 } else { 8 };
        match self.below(kinds) {
            0 => Json::Null,
            1 => Json::Bool(self.chance(50)),
            2 => Json::Int(self.int()),
            3 => Json::Float(self.float()),
            4 | 5 => Json::from(self.text(12)),
            6 => {
                let length = self.below(5);
                Json::Array((0..length).map(|_| self.value(depth - 1)).collect())
            }
            _ => Json::from(self.object(depth - 1)),
        }
    }

    pub fn object(&mut self, depth: usize) -> Object {
        let length = self.below(5);
        (0..length)
            .map(|_| (self.text(6), self.value(depth)))
            .collect()
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for at in (1..items.len()).rev() {
            items.swap(at, self.below(at + 1));
        }
    }
}

pub fn identical(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Float(a), Json::Float(b)) => a.to_bits() == b.to_bits(),
        (Json::Array(a), Json::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| identical(a, b))
        }
        (Json::Object(a), Json::Object(b)) => {
            a.len() == b.len()
                && (a.iter().zip(b.iter()))
                    .all(|((ka, va), (kb, vb))| ka == kb && identical(va, vb))
        }
        (a, b) => a == b,
    }
}

pub fn sorted(value: &Json) -> Json {
    match value {
        Json::Array(items) => Json::Array(items.iter().map(sorted).collect()),
        Json::Object(members) => {
            let mut members: Vec<(&String, &Json)> = members.iter().collect();
            members.sort_by(|a, b| a.0.cmp(b.0));
            Json::from(
                (members.into_iter())
                    .map(|(key, value)| (key.clone(), sorted(value)))
                    .collect::<Object>(),
            )
        }
        other => other.clone(),
    }
}
