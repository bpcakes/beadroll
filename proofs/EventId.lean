import Std

namespace EventId

abbrev Byte := Fin 256

def digit (c : Byte) : Option Nat :=
  if 48 ≤ c.val ∧ c.val ≤ 57 then some (c.val - 48)
  else if 97 ≤ c.val ∧ c.val ≤ 102 then some (c.val - 97 + 10)
  else none

def read : List Byte → Nat → Option Nat
  | [], v => some v
  | c :: cs, v => (digit c).bind fun d => read cs (v * 16 + d)

def dashes : List Nat := [8, 13, 18, 23]

def positions := (List.range 36).filter fun i => !dashes.contains i

def charAt (xs : Array Byte) (i : Nat) : Byte := xs[i]?.getD 0

def reference (xs : Array Byte) : Option Nat :=
  if xs.size == 36 && dashes.all (fun i => charAt xs i == 45) then
    read (positions.map (charAt xs)) 0
  else none

theorem small {c : Byte} {d : Nat} (h : digit c = some d) : d < 16 := by
  unfold digit at h
  split at h
  · simp at h; omega
  · split at h <;> simp at h
    omega

-- Even the last step of a valid parse fits the wire's 128 bits.
theorem bound (cs : List Byte) (start v : Nat) (ok : read cs start = some v) :
    v < (start + 1) * 16 ^ cs.length := by
  induction cs generalizing start with
  | nil => simp [read] at ok; simp [ok]
  | cons c cs ih =>
    cases h : digit c with
    | none => simp [read, h] at ok
    | some d =>
      have hd := small h
      have step := ih (start * 16 + d) (by simpa [read, h] using ok)
      rw [List.length_cons, Nat.pow_succ', ← Nat.mul_assoc]
      exact Nat.lt_of_lt_of_le step (Nat.mul_le_mul_right _ (by omega))

theorem fits {xs : Array Byte} {v : Nat} (ok : reference xs = some v) : v < 2 ^ 128 := by
  unfold reference at ok
  split at ok
  · have limit := bound _ _ _ ok
    rw [List.length_map, show positions.length = 32 from by decide] at limit
    exact limit
  · contradiction

def table : Array Nat := Array.ofFn fun c : Byte => (digit c).getD 255

def lookup (c : Byte) := table[c.val]'(by simp [table, c.isLt])

theorem lookup_eq (c : Byte) : lookup c = (digit c).getD 255 := by
  simp [lookup, table]

theorem mask (x y : Nat) : x ||| y < 16 ↔ x < 16 ∧ y < 16 := by
  constructor
  · intro h
    exact ⟨Nat.lt_of_le_of_lt Nat.left_le_or h, Nat.lt_of_le_of_lt Nat.right_le_or h⟩
  · rintro ⟨hx, hy⟩
    exact Nat.or_lt_two_pow (n := 4) hx hy

def pair (hi lo : Nat) := ((hi <<< 4) ||| lo) % 256

theorem fuse {hi lo : Nat} (v : Nat) (h : hi < 16) (l : lo < 16) :
    v * 256 + pair hi lo = (v * 16 + hi) * 16 + lo := by
  unfold pair
  rw [← Nat.shiftLeft_add_eq_or_of_lt (i := 4) l, Nat.shiftLeft_eq]
  rw [Nat.mod_eq_of_lt (by omega)]
  omega

def pack : List (Byte × Byte) → Nat → Nat → Option Nat
  | [], v, seen => if seen < 16 then some v else none
  | (a, b) :: ps, v, seen =>
    let hi := lookup a
    let lo := lookup b
    pack ps (v * 256 + pair hi lo) (seen ||| hi ||| lo)

def digits (ps : List (Byte × Byte)) := ps.flatMap fun p => [p.1, p.2]

theorem pack_eq (ps : List (Byte × Byte)) (v seen : Nat) :
    pack ps v seen = if seen < 16 then read (digits ps) v else none := by
  induction ps generalizing v seen with
  | nil => simp [pack, digits, read]
  | cons p ps ih =>
    obtain ⟨a, b⟩ := p
    have splitDigits : digits ((a, b) :: ps) = a :: b :: digits ps := rfl
    rw [pack, ih, splitDigits, lookup_eq, lookup_eq]
    cases ha : digit a with
    | none => simp [mask, read, ha]
    | some hi =>
      cases hb : digit b with
      | none => simp [mask, read, ha, hb]
      | some lo => simp [mask, read, ha, hb, small ha, small hb, fuse v (small ha) (small hb)]

def starts : List Nat := [0, 2, 4, 6, 9, 11, 14, 16, 19, 21, 24, 26, 28, 30, 32, 34]

def pairs (xs : Array Byte) :=
  starts.map fun i => (charAt xs i, charAt xs (i + 1))

theorem layout (xs : Array Byte) : digits (pairs xs) = positions.map (charAt xs) := by
  have paired : positions = starts.flatMap (fun i => [i, i + 1]) := by decide
  rw [paired, List.map_flatMap, digits, pairs, List.flatMap_map]
  rfl

def scan (xs : Array Byte) : List Nat → Nat → Nat → Option Nat
  | [], v, seen => if seen < 16 then some v else none
  | i :: is, v, seen =>
    let hi := lookup (charAt xs i)
    let lo := lookup (charAt xs (i + 1))
    scan xs is (v * 256 + pair hi lo) (seen ||| hi ||| lo)

theorem scan_eq (xs : Array Byte) (indices : List Nat) (v seen : Nat) :
    scan xs indices v seen =
      pack (indices.map fun i => (charAt xs i, charAt xs (i + 1))) v seen := by
  induction indices generalizing v seen with
  | nil => rfl
  | cons i is ih => rw [scan, List.map_cons, pack, ih]

def fast (xs : Array Byte) : Option Nat :=
  if xs.size == 36 && charAt xs 8 == 45 && charAt xs 13 == 45 &&
      charAt xs 18 == 45 && charAt xs 23 == 45 then
    scan xs starts 0 0
  else none

theorem fast_eq_reference (xs : Array Byte) : fast xs = reference xs := by
  unfold fast reference
  rw [scan_eq, ← pairs, pack_eq, layout]
  simp [dashes, and_assoc]

-- A non-string dependency has no bytes. Bad elements invalidate the list but
-- the reader still retains the valid IDs in order, including duplicates.
abbrev Field := Option (Array Byte)

def referenceDeps (xs : List Field) : List Nat × Bool :=
  let ids := xs.map fun x => x.bind reference
  (ids.filterMap id, ids.all Option.isSome)

def collect (ids : Array Nat) (valid : Bool) : List Field → List Nat × Bool
  | [] => (ids.toList, valid)
  | x :: xs =>
    match x.bind fast with
    | none => collect ids false xs
    | some i => collect (ids.push i) valid xs

theorem collect_eq (xs : List Field) (ids : Array Nat) (valid : Bool) :
    collect ids valid xs =
      (ids.toList ++ (referenceDeps xs).1, valid && (referenceDeps xs).2) := by
  induction xs generalizing ids valid with
  | nil => simp [collect, referenceDeps]
  | cons x xs ih =>
    have same : fast = reference := funext fast_eq_reference
    rw [collect, same]
    cases h : x.bind reference <;> simp [ih, referenceDeps, h]

theorem deps_eq_reference (xs : List Field) : collect #[] true xs = referenceDeps xs := by
  simp [collect_eq]

end EventId
