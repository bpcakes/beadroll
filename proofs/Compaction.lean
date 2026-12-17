import Std

namespace Compaction

abbrev Id := Nat

-- Positions are stable insertion indices in the journal. Both consumers
-- need these indices as well as a copy of the corresponding rows.
def positions (keys : Array Id) (keep : Id → Bool) :=
  (List.range keys.size).filter fun i => keys[i]?.any keep

def selected {α : Type} (rows : Array α) (indices : List Nat) :=
  indices.filterMap fun i => rows[i]?

def append {α : Type} (rows : Array α) (out : Array α) (i : Nat) :=
  match rows[i]? with
  | none => out
  | some row => out.push row

theorem fold_eq {α : Type} (rows : Array α) (indices : List Nat) (out : Array α) :
    (indices.foldl (append rows) out).toList = out.toList ++ selected rows indices := by
  induction indices generalizing out with
  | nil => simp [selected]
  | cons i is ih =>
    rw [List.foldl_cons, ih]
    cases h : rows[i]? <;> simp [selected, append, h]

theorem exact_count {α : Type} (rows : Array α) (indices : List Nat)
    (bounds : ∀ i ∈ indices, i < rows.size) :
    (selected rows indices).length = indices.length := by
  induction indices with
  | nil => rfl
  | cons i is ih =>
    have inside := bounds i (by simp)
    have rest := ih fun j member => bounds j (by simp [member])
    simp [selected, inside] at rest ⊢
    exact rest

theorem valid (keys : Array Id) (keep : Id → Bool) :
    ∀ i ∈ positions keys keep, i < keys.size := by
  intro i hi
  exact List.mem_range.mp (List.mem_filter.mp hi).1

-- The source is an indexed map, so a key determines its only position.
theorem distinct (keys : Array Id) (keep : Id → Bool)
    (unique : ∀ (i j : Nat) (id : Id), keys[i]? = some id → keys[j]? = some id → i = j) :
    (selected keys (positions keys keep)).Nodup := by
  have once : (positions keys keep).Nodup := List.filter_sublist.nodup List.nodup_range
  refine List.Pairwise.filterMap _ ?_ once
  intro i j ne x a y b same
  subst y
  exact ne (unique i j x a b)

variable {α : Type} (keys : Array Id) (keep : Id → Bool) (rows : Array α)

def reference :=
  let order := positions keys keep
  (order, selected rows order)

def fast :=
  let order := positions keys keep
  let out := order.foldl (append rows) (Array.emptyWithCapacity order.length)
  (order, out.toList)

theorem fast_eq_reference : fast keys keep rows = reference keys keep rows := by
  simp [fast, reference, fold_eq]

theorem capacity (aligned : rows.size = keys.size) :
    let order := positions keys keep
    (selected rows order).length = order.length ∧ order.length ≤ rows.size := by
  constructor
  · apply exact_count
    rw [aligned]
    exact valid keys keep
  · rw [aligned]
    unfold positions
    exact Nat.le_trans (List.length_filter_le _ _) (by simp)

end Compaction
