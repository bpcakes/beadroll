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
structure Slots where
  writers : Array Nat := Array.replicate 8 0
  positions : Array Nat := Array.replicate 8 0
  next : Nat := 0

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

-- Writer tags are hints. They can alias, change or be evicted.
def remember (recent : Slots) (key atIndex : Nat) : Nat × Slots :=
  match recent.writers.idxOf? key with
  | some i =>
    (recent.positions[i]?.getD 0,
      {recent with positions := recent.positions.setIfInBounds i atIndex})
  | none =>
    let i := recent.next
    (atIndex - 1, ⟨recent.writers.setIfInBounds i key,
      recent.positions.setIfInBounds i atIndex, (i + 1) % 8⟩)

theorem slot_lt (recent : Slots) (key atIndex : Nat) (bound : recent.next < 8) :
    (remember recent key atIndex).2.next < 8 := by
  unfold remember
  split
  · exact bound
  · exact Nat.mod_lt _ (by decide)

-- A miss raises the score, a hit lowers it toward zero, and eight stops prediction.
-- Whether or when a prediction is tried has no effect on row contents.
def adjust (misses prior : Nat) (found : Option Nat) : Nat :=
  if found == some prior then misses - 1 else misses + 1

theorem adjust_bound (m i : Nat) (r : Option Nat) (h : m < 8) :
    adjust m i r ≤ 8 := by
  unfold adjust
  split <;> omega

@[inline] def row (misses prior : Nat) (items : Array Nat) (deps : List Id) : Array Nat × Nat :=
  match deps with
  | [dep] =>
    let found := resolve keys idx prior dep
    let out := match found with
      | none => items
      | some i => items.push i
    (out, adjust misses prior found)
  | _ => (extend keys idx items deps, misses)

theorem edges (misses prior : Nat) (items : Array Nat) (deps : List Id) :
    (row keys idx misses prior items deps).1 = extend keys idx items deps := by
  unfold row
  split
  · rw [resolve_eq]
    rename_i dep
    cases h : idx.resolve dep <;> simp [extend, List.filterMap, h]
  · rfl

variable (writer : Id → Nat)

def scan (recent : Slots) (misses : Nat) (starts items : Array Nat) : List Row → Edges
  | [] => ⟨starts, items⟩
  | (id, deps) :: rest =>
    if misses < 8 then
      let hint := remember recent (writer id) starts.size
      let size := items.size
      let next := row keys idx misses hint.1 items deps
      scan hint.2 next.2 (starts.push size) next.1 rest
    else
      ((id, deps) :: rest).foldl (append keys idx) ⟨starts, items⟩

theorem scan_eq (recent : Slots) (misses : Nat) (starts items : Array Nat) (xs : List Row) :
    scan keys idx writer recent misses starts items xs =
      xs.foldl (append keys idx) ⟨starts, items⟩ := by
  induction xs generalizing recent misses starts items with
  | nil => rfl
  | cons event xs ih =>
    obtain ⟨id, deps⟩ := event
    rw [scan]
    split
    · dsimp only
      rw [ih, edges]
      rfl
    · rfl

def fast (writers : Nat) (xs : List Row) :=
  if writers ≤ 8 then scan keys idx writer {} 0 #[] #[] xs else reference keys idx xs

theorem fast_eq_reference (writers : Nat) (xs : List Row) :
    fast keys idx writer writers xs = reference keys idx xs := by
  unfold fast
  split
  · exact scan_eq keys idx writer _ _ _ _ xs
  · rfl

-- A quarantined row can have replacement dependencies. When the quarantine
-- is empty, the scan can take the row directly without probing membership.
def effective (quarantine : List Id) (settled : Id → List Id) (row : Row) : Row :=
  if quarantine.contains row.1 then (row.1, settled row.1) else row

def select (quarantine : List Id) (settled : Id → List Id) (row : Row) : Row :=
  if !quarantine.isEmpty && quarantine.contains row.1 then (row.1, settled row.1) else row

theorem selected_eq (writers : Nat) (quarantine : List Id) (settled : Id → List Id) (xs : List Row) :
    fast keys idx writer writers (xs.map (select quarantine settled)) =
      reference keys idx (xs.map (effective quarantine settled)) := by
  rw [fast_eq_reference]
  cases quarantine <;> rfl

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
