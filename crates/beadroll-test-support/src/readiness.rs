pub const WIDTH: usize = 4;

pub const GATED_ROWS: usize = 16;

pub const GATES: usize = GATED_ROWS * WIDTH;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    ChainHeld,
    ChainFree,
    LatticeHeld,
    LatticeGated,
}

impl Shape {
    pub const ALL: [Shape; 4] = [
        Shape::ChainHeld,
        Shape::ChainFree,
        Shape::LatticeHeld,
        Shape::LatticeGated,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Shape::ChainHeld => "chain_held",
            Shape::ChainFree => "chain_free",
            Shape::LatticeHeld => "lattice_held",
            Shape::LatticeGated => "lattice_gated",
        }
    }

    pub fn linked(self, n: usize) -> Vec<(String, &'static str)> {
        match self {
            Shape::ChainHeld if n == 2 => vec![(key(1), "blocks")],
            Shape::ChainHeld | Shape::ChainFree if n > 2 => vec![(key(n - 1), "parent-child")],
            Shape::ChainHeld | Shape::ChainFree => Vec::new(),
            Shape::LatticeHeld if n <= 1 => Vec::new(),
            Shape::LatticeHeld => lattice(n, 2, (n <= 1 + WIDTH).then_some(1)),
            Shape::LatticeGated if n <= GATES => Vec::new(),
            Shape::LatticeGated => {
                let gate = n - GATES;
                lattice(n, GATES + 1, (gate <= GATES).then_some(gate))
            }
        }
    }
}

fn lattice(n: usize, first: usize, blocker: Option<usize>) -> Vec<(String, &'static str)> {
    let (row, column) = ((n - first) / WIDTH, (n - first) % WIDTH);
    let mut linked = Vec::new();
    if let Some(gate) = blocker {
        linked.push((key(gate), "blocks"));
    }
    if row > 0 {
        let above = |column: usize| key(first + (row - 1) * WIDTH + column % WIDTH);
        linked.push((above(column), "parent-child"));
        linked.push((above(column + 1), "parent-child"));
    }
    linked
}

pub fn sparse_links(n: usize) -> Vec<(String, &'static str)> {
    let mut linked = Vec::new();
    if n > 1 {
        linked.push((key(n / 2), "blocks"));
    }
    if n > 1 && n.is_multiple_of(3) {
        linked.push((key(n - 1), "related"));
    }
    linked
}

pub fn key(n: usize) -> String {
    format!("ex-{n}")
}
