import Std

namespace Partial

abbrev Id := Nat

structure Journal where
  ids : Array Id
  deps : Id → List Id
  resolve : Id → Option Nat

def Exact (j : Journal) : Prop :=
  ∀ i id, j.ids[i]? = some id → ∀ x, j.resolve x = some i ↔ x = id

def keys (j : Journal) (writers : List Nat) : List Id :=
  writers.filterMap fun i => j.ids[i]?

-- For either the placed positions or the whole journal, only these writers name parents.
def reference (j : Journal) (writers : List Nat) : List Id :=
  let ids := keys j writers
  let parents := ids.flatMap j.deps
  (ids.filter fun id => !parents.contains id).mergeSort

def resolveRow (j : Journal) (i : Nat) : List Nat :=
  (j.ids[i]?.toList.flatMap j.deps).filterMap j.resolve

theorem edge (j : Journal) (exactAt : Exact j) (writers : List Nat) (i id : Nat)
    (held : j.ids[i]? = some id) :
    i ∈ writers.flatMap (resolveRow j) ↔ id ∈ (keys j writers).flatMap j.deps := by
  simp only [resolveRow, keys, List.mem_flatMap, List.mem_filterMap, Option.mem_toList,
    exactAt i id held]
  grind

def mark (seen : Array Bool) (i : Nat) := seen.modify i (fun _ => true)

theorem unset (seen : Array Bool) (edges : List Nat) (i : Nat) :
    (edges.foldl mark seen)[i]? = some false ↔ seen[i]? = some false ∧ i ∉ edges := by
  induction edges generalizing seen with
  | nil => simp
  | cons a rest ih =>
    rw [List.foldl_cons, ih]
    by_cases h : a = i
    · subst a
      cases v : seen[i]? <;> simp [mark, Array.getElem?_modify, v]
    · simp [mark, Array.getElem?_modify, h, Ne.symm h]

def scan (rows : Nat → List Nat) (writers : List Nat) (seen : Array Bool) : Array Bool :=
  writers.foldl (fun acc w => (rows w).foldl mark acc) seen

theorem scan_eq (rows : Nat → List Nat) (writers : List Nat) (seen : Array Bool) :
    scan rows writers seen = (writers.flatMap rows).foldl mark seen := by
  induction writers generalizing seen with
  | nil => rfl
  | cons w rest ih =>
    rw [List.flatMap_cons, List.foldl_append, ← ih]
    rfl

def pick (j : Journal) (seen : Array Bool) (i : Nat) : Option Id :=
  if seen[i]? = some false then j.ids[i]? else none

theorem pick_eq (j : Journal) (exactAt : Exact j) (writers : List Nat) (i : Nat) :
    pick j (scan (resolveRow j) writers (Array.replicate j.ids.size false)) i =
      j.ids[i]?.filter (fun id => !((keys j writers).flatMap j.deps).contains id) := by
  unfold pick
  simp only [scan_eq, unset]
  cases h : j.ids[i]? with
  | none => simp
  | some id =>
    have lt := (Array.getElem?_eq_some_iff.mp h).1
    simp [lt, edge j exactAt writers i id h, Option.filter]

def select (j : Journal) (rows : Nat → List Nat) (writers : List Nat) : List Id :=
  let seen := scan rows writers (Array.replicate j.ids.size false)
  (writers.filterMap (pick j seen)).mergeSort

theorem indexed (j : Journal) (exactAt : Exact j) (writers : List Nat) :
    select j (resolveRow j) writers = reference j writers := by
  have same := funext (pick_eq j exactAt writers)
  unfold select reference keys
  dsimp only
  rw [same]
  simp [List.filter_filterMap, keys]

-- The cause lists are the rows built while ordering, before any edges are discharged.
def fast (j : Journal) (rows : Nat → List Nat) (writers : List Nat) : List Id :=
  if writers.isEmpty then [] else select j rows writers

theorem fast_eq_reference (j : Journal) (exactAt : Exact j)
    (rows : Nat → List Nat) (built : ∀ i, rows i = resolveRow j i) (writers : List Nat) :
    fast j rows writers = reference j writers := by
  calc
    fast j rows writers = select j rows writers := by
      cases writers <;> simp [fast, select]
    _ = select j (resolveRow j) writers := by rw [funext built]
    _ = reference j writers := indexed j exactAt writers

theorem both (j : Journal) (exactAt : Exact j)
    (rows : Nat → List Nat) (built : ∀ i, rows i = resolveRow j i) (placed : List Nat) :
    let all := List.range j.ids.size
    (fast j rows all, fast j rows placed) = (reference j all, reference j placed) := by
  simp only [fast_eq_reference j exactAt rows built]

end Partial
