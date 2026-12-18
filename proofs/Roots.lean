import Std

namespace Roots

abbrev Item := Nat × Nat

-- The ready queue removes the least (event ID, storage position) first.
def before (a b : Item) := decide (a.1 < b.1 ∨ (a.1 = b.1 ∧ a.2 ≤ b.2))

def drain (release : Nat → List Item) : Nat → List Item → List Item
  | 0, _ | _, [] => []
  | n + 1, x :: xs => x :: drain release n ((xs ++ release x.2).mergeSort before)

theorem sorted (xs : List Item) :
    (xs.mergeSort before).Pairwise (fun a b => before a b) := by
  exact List.pairwise_mergeSort (le := before)
    (by simp [before]; intros; omega) (by simp [before]; intros; omega) xs

-- With no edges, popping a root never releases another event.
theorem drain_eq (xs : List Item) (ordered : xs.Pairwise (fun a b => before a b)) :
    drain (fun _ => []) xs.length xs = xs := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    have tail := (List.pairwise_cons.mp ordered).2
    rw [List.length_cons, drain, List.append_nil, List.mergeSort_of_pairwise tail, ih tail]

theorem keys (ids : List Nat) (unique : ids.Nodup) :
    (ids.zipIdx.mergeSort before).map Prod.fst = ids.mergeSort := by
  have cmp : ∀ a ∈ ids.zipIdx, ∀ b ∈ ids.zipIdx,
      before a b = decide (a.1 ≤ b.1) := by
    rintro ⟨x, i⟩ hx ⟨y, j⟩ hy
    have xi := List.mem_zipIdx_iff_getElem?.mp hx
    have yj := List.mem_zipIdx_iff_getElem?.mp hy
    have same : x = y → i = j := by
      intro eq
      exact unique.eq_of_getElem?_eq (List.getElem?_eq_some_iff.mp xi).1
        (xi.trans (by rw [eq, yj]))
    apply Bool.eq_iff_iff.mpr
    simp only [before, decide_eq_true_eq]
    omega
  rw [List.map_mergeSort (s := fun x y => decide (x ≤ y)) cmp, List.zipIdx_map_fst]

structure Result where
  ordered : List Nat
  pending : List Nat
  heads : List Nat
  causes : Nat → List Nat

-- Reference order and frontier for an unquarantined graph with empty rows.
def reference (ids : List Nat) : Result :=
  let ready := ids.zipIdx.mergeSort before
  let placed := drain (fun _ => []) ready.length ready
  let pending := ids.zipIdx.filter fun p => !placed.contains p
  let named := ids.flatMap fun _ => ([] : List Nat)
  ⟨placed.map Prod.snd, pending.map Prod.snd,
    (ids.filter (fun id => !named.contains id)).mergeSort, fun _ => []⟩

def fast (ids : List Nat) : Result :=
  let entries := ids.zipIdx.mergeSort before
  ⟨entries.map Prod.snd, [], entries.map Prod.fst, fun _ => []⟩

theorem fast_eq_reference (ids : List Nat) (unique : ids.Nodup) :
    fast ids = reference ids := by
  have empty : (ids.zipIdx.filter fun p => !(ids.zipIdx.mergeSort before).contains p) = [] := by
    apply List.filter_eq_nil_iff.mpr
    intro p hp
    simp [hp]
  unfold fast reference
  dsimp only
  rw [drain_eq _ (sorted _), empty, keys ids unique]
  simp
  rw [show (ids.filter fun _ => true) = ids from List.filter_eq_self.mpr (by simp)]

end Roots
