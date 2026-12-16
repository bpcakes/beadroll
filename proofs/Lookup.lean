import Std

namespace Lookup

structure Id where
  high : UInt64
  low : UInt64
  deriving BEq, ReflBEq, LawfulBEq, Hashable

structure Index (keys : Array Id) where
  resolve : Id → Option Nat
  exactAt : ∀ i id, keys[i]? = some id → ∀ x, resolve x = some i ↔ x = id

abbrev Row := Id × List Id
abbrev Slots := Array Nat

-- Each row starts at the old length of the flat edge table.
structure Edges where
  starts : Array Nat := #[]
  items : Array Nat := #[]
  deriving BEq

variable (keys : Array Id) (idx : Index keys)

def extend (items : Array Nat) (deps : List Id) :=
  (deps.filterMap idx.resolve).foldl Array.push items

def append (g : Edges) (event : Row) : Edges :=
  ⟨g.starts.push g.items.size, extend keys idx g.items event.2⟩

def reference (events : List Row) := events.foldl (append keys idx) {}

-- An uninitialized or colliding slot is usable only if the full key matches.
@[inline] def resolve (hint : Nat) (id : Id) :=
  if h : hint < keys.size then
    if keys[hint] == id then some hint else idx.resolve id
  else idx.resolve id

theorem resolve_eq (hint : Nat) (id : Id) : resolve keys idx hint id = idx.resolve id := by
  unfold resolve
  split
  · next bound =>
      split
      · next same =>
          have found : keys[hint]? = some id := by
            simp [bound, beq_iff_eq.mp same]
          exact ((idx.exactAt hint id found id).mpr rfl).symm
      · rfl
  · rfl

@[inline] def slot (id : Id) := (id.low % 32).toNat

theorem slot_eq (id : Id) : slot id = id.low.toNat % 32 := by
  simp [slot, UInt64.toNat_mod]

@[inline] def row (recent : Slots) (items : Array Nat) (deps : List Id) : Array Nat :=
  match deps with
  | [dep] =>
    match resolve keys idx (recent[slot dep]?.getD 0) dep with
    | none => items
    | some i => items.push i
  | _ => extend keys idx items deps

theorem edges (recent : Slots) (items : Array Nat) (deps : List Id) :
    row keys idx recent items deps = extend keys idx items deps := by
  unfold row
  split
  · rw [resolve_eq]
    rename_i dep
    cases h : idx.resolve dep <;> simp [extend, List.filterMap, h]
  · rfl

def scan (recent : Slots) (starts items : Array Nat) : List Row → Edges
  | [] => ⟨starts, items⟩
  | (id, deps) :: rest =>
    let size := items.size
    let next := row keys idx recent items deps
    scan (recent.setIfInBounds (slot id) starts.size) (starts.push size) next rest

theorem scan_eq (recent : Slots) (starts items : Array Nat) (xs : List Row) :
    scan keys idx recent starts items xs =
      xs.foldl (append keys idx) ⟨starts, items⟩ := by
  induction xs generalizing recent starts items with
  | nil => rfl
  | cons event xs ih =>
    obtain ⟨id, deps⟩ := event
    rw [scan, edges, ih]
    rfl

def fast (xs : List Row) := scan keys idx (Array.replicate 32 0) #[] #[] xs

theorem fast_eq_reference (xs : List Row) : fast keys idx xs = reference keys idx xs :=
  scan_eq keys idx _ _ _ xs

structure Cursor where
  previous : Nat
  next : Nat
  misses : Nat

@[inline] def find (c : Cursor) (id : Id) :=
  if c.misses ≥ 4 then idx.resolve id else resolve keys idx c.next id

theorem find_eq (c : Cursor) (id : Id) :
    find keys idx c id = idx.resolve id := by
  simp [find, resolve_eq]

@[inline] def advance (limit : Nat) (c : Cursor) (found : Option Nat) : Cursor :=
  if c.misses ≥ 4 then c else
    match found with
    | none => {c with misses := c.misses + 1}
    | some i =>
      let misses := if i == c.next then 0 else c.misses + 1
      ⟨i, min limit (i + max (i - c.previous) 1), misses⟩

def positions (limit : Nat) (c : Cursor) (out : Array (Option Nat)) :
    List Id → Array (Option Nat)
  | [] => out
  | id :: ids =>
    let found := find keys idx c id
    positions limit (advance limit c found) (out.push found) ids

def collect (out : Array (Option Nat)) (id : Id) := out.push (idx.resolve id)

theorem positions_eq (limit : Nat) (c : Cursor) (out : Array (Option Nat)) (xs : List Id) :
    positions keys idx limit c out xs = xs.foldl (collect keys idx) out := by
  induction xs generalizing c out with
  | nil => rfl
  | cons id ids ih =>
    rw [positions, find_eq, ih]
    rfl

theorem chain_eq (limit start : Nat) (xs : List Id) :
    positions keys idx limit ⟨start, start, 0⟩ #[] xs = xs.foldl (collect keys idx) #[] :=
  positions_eq keys idx limit _ _ xs

end Lookup
