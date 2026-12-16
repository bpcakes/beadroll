import Std

namespace Clock

-- One observed, non-linked cause supplies the entire input clock. The
-- child's chain is already in its sorted set at the given slot.
structure Row where
  setId : Nat
  start : Nat
  width : Nat

structure Result where
  broken : Bool
  row : Row
  positions : Array Nat

def read (data : Array Nat) (r : Row) :=
  data.extract r.start (r.start + r.width)

def previous (applicable : List Nat) (n : Nat) :=
  (applicable.takeWhile (· < n)).getLast?

def broken (applicable : List Nat) (n seen : Nat) :=
  (previous applicable n).any (fun p => decide (seen < p))

-- Recording reuses the parent if nothing changed. Raising an existing
-- chain never changes the set of chains, even when a new row is needed.
def record (data : Array Nat) (parent : Row) (raised : Array Nat) : Result :=
  if raised = read data parent then ⟨false, parent, data⟩
  else ⟨false, {parent with start := data.size}, data ++ raised⟩

def reference (data : Array Nat) (parent : Row) (applicable : List Nat)
    (slot n : Nat) : Option Result := do
  let values := read data parent
  let seen ← values[slot]?
  if broken applicable n seen then return ⟨true, parent, data⟩
  return record data parent (values.setIfInBounds slot (max seen n))

theorem covered (applicable : List Nat) (seen : Nat) :
    broken applicable (seen + 1) seen = false := by
  unfold broken previous
  cases h : (applicable.takeWhile (· < seen + 1)).getLast? with
  | none => rfl
  | some p =>
    have mem := List.mem_of_mem_getLast? h
    have lt := of_decide_eq_true (List.all_eq_true.mp List.all_takeWhile p mem)
    simp
    omega

theorem changed (values : Array Nat) (slot seen : Nat) (held : values[slot]? = some seen) :
    values.setIfInBounds slot (seen + 1) ≠ values := by
  intro eq
  have lt := (Array.getElem?_eq_some_iff.mp held).1
  have newer := Array.getElem?_setIfInBounds_self_of_lt (a := seen + 1) lt
  rw [eq, held] at newer
  simp at newer

theorem copyFirst (data values : Array Nat) (slot n : Nat) :
    (data ++ values).setIfInBounds (data.size + slot) n =
      data ++ values.setIfInBounds slot n := by
  rw [Array.setIfInBounds_append_right (by omega)]
  simp

def advance (data : Array Nat) (parent : Row) (slot n : Nat) : Result :=
  let copy := data ++ read data parent
  ⟨false, {parent with start := data.size}, copy.setIfInBounds (data.size + slot) n⟩

theorem next (data : Array Nat) (parent : Row) (applicable : List Nat)
    (slot seen : Nat) (held : (read data parent)[slot]? = some seen) :
    some (advance data parent slot (seen + 1)) =
      reference data parent applicable slot (seen + 1) := by
  unfold advance
  dsimp only
  rw [copyFirst]
  simp [reference, held, covered, record, changed _ _ _ held]

def fast (data : Array Nat) (parent : Row) (applicable : List Nat)
    (slot n : Nat) : Option Result :=
  if (read data parent)[slot]?.any (fun p => p + 1 == n) then
    some (advance data parent slot n)
  else reference data parent applicable slot n

theorem fast_eq_reference (data : Array Nat) (parent : Row) (applicable : List Nat)
    (slot n : Nat) :
    fast data parent applicable slot n = reference data parent applicable slot n := by
  unfold fast
  split
  · next matchPos =>
      cases h : (read data parent)[slot]? with
      | none => simp [h] at matchPos
      | some p =>
        simp [h] at matchPos
        subst n
        exact next data parent applicable slot p h
  · rfl

end Clock
