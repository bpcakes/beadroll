import Std

namespace Frontier

abbrev Id := Nat

structure Journal where
  ids : List Id
  placed : List Id
  deps : Id → List Id
  quarantined : Id → Bool

-- A head is a candidate that none of the trusted writers names as a cause.
def heads (deps : Id → List Id) (candidates writers : List Id) : List Id :=
  let named := writers.flatMap deps
  (candidates.filter fun id => !named.contains id).mergeSort

def reference (j : Journal) : List Id × List Id :=
  (heads j.deps j.ids j.ids,
   heads j.deps j.placed (j.placed.filter fun id => !j.quarantined id))

theorem sorted_eq {xs ys : List Id} (same : xs.Perm ys) : xs.mergeSort = ys.mergeSort := by
  have sorted (l : List Id) : l.mergeSort.Pairwise (· ≤ ·) := by
    simpa using List.pairwise_mergeSort (le := fun a b : Nat => decide (a ≤ b))
      (by simp; omega) (by simp; omega) l
  exact List.Perm.eq_of_pairwise (fun _ _ _ _ => Nat.le_antisymm) (sorted xs) (sorted ys)
    ((List.mergeSort_perm _ _).trans (same.trans (List.mergeSort_perm _ _).symm))

theorem sameHeads (j : Journal) (allPlaced : j.placed.Perm j.ids)
    (trusted : ∀ id ∈ j.ids, j.quarantined id = false) :
    reference j = (heads j.deps j.ids j.ids, heads j.deps j.ids j.ids) := by
  have keep : j.placed.filter (fun id => !j.quarantined id) = j.placed := by
    apply List.filter_eq_self.mpr
    intro id h
    simp [trusted id (allPlaced.mem_iff.mp h)]
  have same : (fun id => !(j.placed.flatMap j.deps).contains id) =
      (fun id => !(j.ids.flatMap j.deps).contains id) := by
    funext id
    simp [allPlaced.mem_iff]
  unfold reference
  rw [keep]
  unfold heads
  dsimp only
  rw [same]
  congr 1
  exact sorted_eq (allPlaced.filter _)

-- Unresolved IDs contribute no edge. Each resolved index names exactly its own ID.
structure Index (ids : List Id) where
  resolve : Id → Option Nat
  exactAt : ∀ i id, ids[i]? = some id → ∀ x, resolve x = some i ↔ x = id

def causes (j : Journal) (idx : Index j.ids) : List Nat :=
  j.ids.flatMap fun id => (j.deps id).filterMap idx.resolve

theorem edge_iff (j : Journal) (idx : Index j.ids) (i id : Nat) (h : j.ids[i]? = some id) :
    i ∈ causes j idx ↔ id ∈ j.ids.flatMap j.deps := by
  simp [causes, List.mem_flatMap, List.mem_filterMap, idx.exactAt i id h]

def bump (counts : Array Nat) (i : Nat) : Array Nat :=
  counts.modify i (· + 1)

theorem bucket (edges : List Nat) (counts : Array Nat) (i n : Nat)
    (h : counts[i]? = some n) :
    (edges.foldl bump counts)[i]? = some (n + edges.count i) := by
  induction edges generalizing counts n with
  | nil => simp [h]
  | cons a rest ih =>
    rw [List.foldl_cons, List.count_cons]
    by_cases ha : a = i
    · subst a
      have step : (bump counts i)[i]? = some (n + 1) := by
        simp [bump, Array.getElem?_modify, h]
      rw [ih _ _ step]
      simp
      omega
    · have step : (bump counts a)[i]? = some n := by
        simp [bump, Array.getElem?_modify, h, ha]
      rw [ih _ _ step]
      simp [ha]

-- Prefix sums delimit the rows of the reverse graph built by Lists::reversed.
def offsets (size : Nat) (edges : List Nat) : Array Nat :=
  let counts := edges.foldl bump (Array.replicate size 0)
  (counts.toList.scanl (· + ·) 0).toArray

theorem emptyRow (counts : List Nat) (i n start : Nat) (h : counts[i]? = some n) :
    let starts := counts.scanl (· + ·) start
    starts[i]? = starts[i + 1]? ↔ n = 0 := by
  induction counts generalizing start i with
  | nil => simp at h
  | cons a rest ih =>
    cases i with
    | zero =>
      simp only [List.getElem?_cons_zero, Option.some.injEq] at h
      subst n
      simp [List.scanl_cons]
    | succ i =>
      simp only [List.scanl_cons, List.getElem?_cons_succ]
      exact ih i (start + a) (by simpa using h)

def sinks (ids : List Id) (starts : Array Nat) : List Id :=
  (ids.zipIdx.filter (fun p => starts[p.2]? == starts[p.2 + 1]?)).map Prod.fst |>.mergeSort

theorem sinks_eq (j : Journal) (idx : Index j.ids) :
    sinks j.ids (offsets j.ids.length (causes j idx)) = heads j.deps j.ids j.ids := by
  let starts := offsets j.ids.length (causes j idx)
  have row : ∀ p ∈ j.ids.zipIdx,
      (starts[p.2]? == starts[p.2 + 1]?) = (!(j.ids.flatMap j.deps).contains p.1) := by
    rintro ⟨id, i⟩ h
    have atId : j.ids[i]? = some id := List.mem_zipIdx_iff_getElem?.mp h
    obtain ⟨hi, _⟩ := List.getElem?_eq_some_iff.mp atId
    have count := bucket (causes j idx) (Array.replicate j.ids.length 0) i 0
      (by simp [hi])
    simp only [Nat.zero_add] at count
    have eq := emptyRow _ _ _ 0 (Array.getElem?_toList.trans count)
    apply Bool.eq_iff_iff.mpr
    simp [starts, offsets, eq, List.count_eq_zero, edge_iff j idx i id atId]
  unfold sinks heads
  rw [List.filter_congr row]
  have filtered := List.filter_map (l := j.ids.zipIdx) (f := Prod.fst)
    (p := fun id => !(j.ids.flatMap j.deps).contains id)
  rw [List.zipIdx_map_fst] at filtered
  exact congrArg (fun l : List Id => l.mergeSort) filtered.symm

def fast (j : Journal) (starts : Array Nat) : List Id × List Id :=
  let both := sinks j.ids starts
  (both, both)

theorem fast_eq_reference (j : Journal) (idx : Index j.ids)
    (allPlaced : j.placed.Perm j.ids) (trusted : ∀ id ∈ j.ids, j.quarantined id = false) :
    fast j (offsets j.ids.length (causes j idx)) = reference j := by
  calc
    fast j (offsets j.ids.length (causes j idx)) =
        (heads j.deps j.ids j.ids, heads j.deps j.ids j.ids) := by
      simp only [fast, sinks_eq]
    _ = reference j := (sameHeads j allPlaced trusted).symm

end Frontier
