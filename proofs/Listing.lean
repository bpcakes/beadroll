import Std

namespace Listing

-- Positions identify input rows. The primary comparison includes priority,
-- creation time and issue key, and can tie on distinct rows.
structure Ranking where
  le : Nat → Nat → Bool
  trans : ∀ i j k, le i j → le j k → le i k
  total : ∀ i j, le i j || le j i

variable (r : Ranking)

-- The creation field is always stored. A JSON null, like every other
-- non-string value, contributes the empty string to the key.
theorem creation_key {α : Type} (string : α → Option String) (isNull : α → Bool)
    (null : ∀ v, isNull v → string v = none) (v : α) :
    (((some v).filter (fun x => !isNull x)).bind string).getD "" =
      (string v).getD "" := by
  cases h : isNull v with
  | false => simp [Option.filter, h]
  | true => simp [Option.filter, h, null v h]

def reference (n skip width : Nat) :=
  (((List.range n).mergeSort r.le).drop skip).take width

-- Extend a stable comparison with the original input position.
def before (i j : Nat) := List.zipIdxLE r.le (i, i) (j, j)

theorem before_iff (i j : Nat) :
    before r i j ↔ r.le i j ∧ (r.le j i → i ≤ j) := by
  cases h : r.le i j <;> cases g : r.le j i <;> simp [before, List.zipIdxLE, h, g]

theorem trans (i j k : Nat) (a : before r i j) (b : before r j k) : before r i k := by
  obtain ⟨ij, ij'⟩ := (before_iff r i j).mp a
  obtain ⟨jk, jk'⟩ := (before_iff r j k).mp b
  refine (before_iff r i k).mpr ⟨r.trans i j k ij jk, ?_⟩
  intro ki
  exact Nat.le_trans (ij' (r.trans j k i jk ki)) (jk' (r.trans k i j ki ij))

theorem total (i j : Nat) : before r i j || before r j i := by
  have main := r.total i j
  simp only [Bool.or_eq_true, before_iff] at main ⊢
  cases h : r.le i j <;> cases g : r.le j i <;> simp [h, g] at main ⊢ <;> omega

theorem antisymm (i j : Nat) (a : before r i j) (b : before r j i) : i = j := by
  obtain ⟨ij, ij'⟩ := (before_iff r i j).mp a
  obtain ⟨ji, ji'⟩ := (before_iff r j i).mp b
  exact Nat.le_antisymm (ij' ji) (ji' ij)

theorem stable (n : Nat) :
    (List.range n).mergeSort (before r) = (List.range n).mergeSort r.le := by
  have index : ∀ p ∈ (List.range n).zipIdx, p.1 = p.2 := by
    intro p mem
    simpa using List.fst_eq_of_mem_zipIdx mem
  have same := List.map_mergeSort (r := List.zipIdxLE r.le) (s := before r)
    (f := Prod.fst) (l := (List.range n).zipIdx) (by
      intro a ha b hb
      simp only [before, List.zipIdxLE, index a ha, index b hb])
  rw [List.mergeSort_zipIdx, List.zipIdx_map_fst] at same
  exact same.symm

-- The two parts can be in any internal order. Sorting the concatenation
-- is equivalent to sorting each half if every left key precedes every right key.
def Cut (xs a b : List Nat) :=
  (a ++ b).Perm xs ∧ ∀ x ∈ a, ∀ y ∈ b, before r x y

theorem split_sort (xs a b : List Nat) (cut : Cut r xs a b) :
    xs.mergeSort (before r) = a.mergeSort (before r) ++ b.mergeSort (before r) := by
  have sorted := List.pairwise_mergeSort (trans r) (total r)
  apply List.Perm.eq_of_pairwise (le := fun x y => before r x y = true)
    (fun x y _ _ => antisymm r x y) (sorted xs)
  · apply List.pairwise_append.mpr
    refine ⟨sorted a, sorted b, ?_⟩
    simpa only [List.mem_mergeSort] using cut.2
  · exact (List.mergeSort_perm _ _).trans
      (((List.mergeSort_perm a _).append (List.mergeSort_perm b _)).trans cut.1).symm

-- This is the contract needed from an in-place selection primitive.
theorem selected (xs a b : List Nat) (cut : Cut r xs a b) :
    (xs.mergeSort (before r)).take a.length = a.mergeSort (before r) := by
  rw [split_sort r xs a b cut, List.take_append_of_le_length (by simp)]
  exact List.take_of_length_le (by simp)

-- Rust sorts the selected prefix in place and retains an arbitrary tail.
-- The caller observes only the original length and the requested page.
theorem window (n skip width : Nat) (a b : List Nat)
    (cut : Cut r (List.range n) a b) (size : a.length = skip + width) :
    let rows := a.mergeSort (before r) ++ b
    (rows.length, (rows.drop skip).take width) = (n, reference r n skip width) := by
  dsimp only
  apply Prod.ext
  · simpa using cut.1.length_eq
  · have slice (xs : List Nat) :
        (xs.take (skip + width)).drop skip = (xs.drop skip).take width := by
      rw [List.drop_take, Nat.add_sub_cancel_left]
    dsimp only
    rw [← slice, ← size, List.take_append_of_le_length (by simp),
      List.take_of_length_le (by simp), ← selected r _ _ _ cut, size, stable, slice]
    rfl

theorem partitioned (xs : List Nat) (pivot : Nat) :
    let halves := xs.partition (fun i => before r i pivot)
    Cut r xs halves.1 halves.2 := by
  simp only [List.partition_eq_filter_filter]
  refine ⟨List.filter_append_perm _ _, ?_⟩
  intro x hx y hy
  have left := (List.mem_filter.mp hx).2
  have right := (List.mem_filter.mp hy).2
  have p := total r pivot y
  simp only [Function.comp_apply, Bool.not_eq_true'] at right
  simp [right] at p
  exact trans r x pivot y left p

-- Use a bounded number of pivot partitions. Only the half containing
-- the cut needs another selection. Sorting is the fallback at depth zero.
def prefixOf (k : Nat) (xs : List Nat) : Nat → List Nat
  | 0 => (xs.mergeSort (before r)).take k
  | fuel + 1 =>
    if k = 0 then []
    else if xs.length ≤ k then xs.mergeSort (before r)
    else
      let pivot := xs[xs.length / 2]?.getD 0
      let (a, b) := xs.partition (fun i => before r i pivot)
      if k ≤ a.length then prefixOf k a fuel
      else a.mergeSort (before r) ++ prefixOf (k - a.length) b fuel

theorem prefix_eq (fuel k : Nat) (xs : List Nat) :
    prefixOf r k xs fuel = (xs.mergeSort (before r)).take k := by
  induction fuel generalizing xs k with
  | zero => rfl
  | succ fuel ih =>
    rw [prefixOf]
    split
    · simp_all
    split
    · next large => exact (List.take_of_length_le (by simpa using large)).symm
    let pivot := xs[xs.length / 2]?.getD 0
    have parts := partitioned r xs pivot
    generalize h : xs.partition (fun i => before r i pivot) = parts' at parts
    obtain ⟨a, b⟩ := parts'
    change Cut r xs a b at parts
    simp only [pivot] at h
    simp only [h, split_sort r xs a b parts]
    split
    · next left =>
      rw [ih, List.take_append_of_le_length (by simpa using left)]
    · next right =>
      rw [ih, List.take_append, List.length_mergeSort,
        List.take_of_length_le (l := a.mergeSort (before r)) (by simp; omega)]

def fast (fuel n skip width : Nat) :=
  (prefixOf r (skip + width) (List.range n) fuel).drop skip

theorem fast_eq_reference (fuel n skip width : Nat) :
    fast r fuel n skip width = reference r n skip width := by
  rw [fast, prefix_eq, stable, List.drop_take, Nat.add_sub_cancel_left]
  rfl

-- Consecutive comparisons are enough to recognize ordered pages.
def adjacent (le : Nat → Nat → Bool) : List Nat → Bool
  | i :: j :: tail => le i j && adjacent le (j :: tail)
  | _ => true

theorem allPairs (le : Nat → Nat → Bool) (chain : ∀ i j k, le i j → le j k → le i k) :
    ∀ xs, adjacent le xs → xs.Pairwise (fun i j => le i j = true)
  | [], _ => .nil
  | [_], _ => by simp
  | i :: j :: tail, test => by
    rw [adjacent, Bool.and_eq_true] at test
    obtain ⟨ij, rest⟩ := test
    have sorted := allPairs le chain (j :: tail) rest
    refine List.pairwise_cons.mpr ⟨?_, sorted⟩
    intro k member
    rcases List.mem_cons.mp member with rfl | later
    · exact ij
    · exact chain i j k ij ((List.pairwise_cons.mp sorted).1 k later)

theorem ordered (n : Nat) (test : adjacent r.le (List.range n)) :
    List.range n = (List.range n).mergeSort r.le :=
  (List.mergeSort_of_pairwise (allPairs r.le r.trans _ test)).symm

-- Only a strict descent can be reversed without reversing a tie.
def descending (i j : Nat) := !r.le i j

theorem strict (i j k : Nat) (a : descending r i j) (b : descending r j k) :
    descending r i k := by
  have ji := r.total i j
  simp [descending] at a b ⊢
  simp [a] at ji
  cases h : r.le i k with
  | false => rfl
  | true =>
    have jk := r.trans j i k ji h
    simp [b] at jk

theorem reversed (n : Nat) (test : adjacent (descending r) (List.range n)) :
    (List.range n).reverse = (List.range n).mergeSort r.le := by
  rw [← stable]
  have sorted : (List.range n).reverse.Pairwise (fun i j => before r i j = true) := by
    apply List.pairwise_reverse.mpr
    apply (allPairs _ (strict r) _ test).imp
    intro i j h
    have p := r.total i j
    simp [descending] at h
    simp [before_iff, h] at p ⊢
    exact p
  exact List.Perm.eq_of_pairwise (le := fun i j => before r i j = true)
    (fun i j _ _ => antisymm r i j)
    sorted (List.pairwise_mergeSort (trans r) (total r) _)
    ((List.reverse_perm _).trans (List.mergeSort_perm _ _).symm)

def checked (fuel n skip width : Nat) :=
  let ids := List.range n
  if adjacent r.le ids then (ids.drop skip).take width
  else if adjacent (descending r) ids then (ids.reverse.drop skip).take width
  else fast r fuel n skip width

theorem checked_eq_reference (fuel n skip width : Nat) :
    checked r fuel n skip width = reference r n skip width := by
  simp only [checked]
  split
  · next ok => rw [reference, ← ordered r n ok]
  split
  · next ok => rw [reference, ← reversed r n ok]
  exact fast_eq_reference r fuel n skip width

def page (fuel n skip width : Nat) :=
  if n < 256 ∨ skip + width > n / 8 then reference r n skip width
  else checked r fuel n skip width

theorem page_eq_reference (fuel n skip width : Nat) :
    page r fuel n skip width = reference r n skip width := by
  simp [page, checked_eq_reference]

end Listing
