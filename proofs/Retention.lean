import Std

namespace Retention

abbrev Id := Nat

-- Retain events named by the projection, in the journal's original order.
-- Requests can repeat or name events absent from this journal.
def reference (keys : Array Id) (wanted : List Id) :=
  (List.range keys.size).filter fun i => keys[i]?.any wanted.contains

def withSet (keys : Array Id) (wanted : List Id) :=
  let ids := Std.ExtHashSet.ofList wanted
  (List.range keys.size).filter fun i => keys[i]?.any ids.contains

theorem set_eq (keys : Array Id) (wanted : List Id) :
    withSet keys wanted = reference keys wanted := by
  unfold withSet reference
  apply List.filter_congr
  intro i _
  cases keys[i]? <;> simp

-- The event map already supplies both keys in insertion order and their positions.
structure Index (keys : Array Id) where
  locate : Id → Option Nat
  exactAt : ∀ i id, locate id = some i ↔ keys[i]? = some id

variable {keys : Array Id} (index : Index keys)

theorem in_bounds {id : Id} {i : Nat} (found : index.locate id = some i) :
    i < keys.size := by
  obtain ⟨h, _⟩ := Array.getElem?_eq_some_iff.mp ((index.exactAt i id).mp found)
  exact h

abbrev Word := BitVec 64
abbrev Words := Array Word

def one (i : Nat) := (1#64) <<< i

theorem one_at {i j : Nat} (hi : i < 64) :
    (one j).getLsbD i = decide (i = j) := by
  apply Bool.eq_iff_iff.mpr
  simp only [one, BitVec.getLsbD_shiftLeft, BitVec.getLsbD_one, Bool.and_eq_true_iff,
    Bool.not_eq_true', decide_eq_true_eq, decide_eq_false_iff_not]
  omega

def slots (w : Word) := (List.range 64).filter w.getLsbD

def pop (w : Word) := w &&& ~~~(one w.ctz.toNat)

theorem slots_pop {w : Word} (nz : w ≠ 0#64) :
    slots w = w.ctz.toNat :: slots (pop w) := by
  let k := w.ctz.toNat
  have inside : k < 64 := by
    have h := BitVec.ctz_lt_iff_ne_zero.mpr nz
    simpa [k, BitVec.lt_def] using h
  have splitRange : List.range 64 =
      List.range k ++ k :: (List.range (63 - k)).map (k + 1 + ·) := by
    have h := List.range_add (n := k+1) (m := 63-k)
    rw [show k+1+(63-k) = 64 by omega, List.range_succ (n := k)] at h
    simpa [List.append_assoc] using h
  have low : (List.range k).filter w.getLsbD = [] := by
    apply List.filter_eq_nil_iff.mpr
    intro i hi
    simp [BitVec.getLsbD_false_of_lt_ctz (x := w) (List.mem_range.mp hi)]
  have low' : (List.range k).filter (pop w).getLsbD = [] := by
    apply List.filter_eq_nil_iff.mpr
    intro i hi
    simp [pop, BitVec.getLsbD_false_of_lt_ctz (x := w) (List.mem_range.mp hi)]
  have first : w.getLsbD k = true := BitVec.getLsbD_true_ctz_of_ne_zero nz
  have clear : (pop w).getLsbD k = false := by simp [pop, one_at inside, k]
  unfold slots
  rw [splitRange, List.filter_append, List.filter_append, low, low']
  simp only [List.nil_append, List.filter_cons, first, clear, ↓reduceIte, Bool.false_eq_true]
  congr 1
  apply List.filter_congr
  intro i hi
  obtain ⟨j, hj, rfl⟩ := List.mem_map.mp hi
  have jBound := List.mem_range.mp hj
  have bound : k + 1 + j < 64 := by omega
  have ne : k + 1 + j ≠ w.ctz.toNat := by change k + 1 + j ≠ k; omega
  simp only [pop, BitVec.getLsbD_and, BitVec.getLsbD_not, one_at bound]
  simp [ne, bound]

def emit (w : Word) : List Nat :=
  if w = 0#64 then []
  else w.ctz.toNat :: emit (pop w)
termination_by (slots w).length
decreasing_by
  have nz : w ≠ 0#64 := by assumption
  rw [slots_pop nz]
  simp

theorem emit_eq (w : Word) : emit w = slots w := by
  rw [emit]
  split
  · subst w
    simp [slots]
  · rename_i h
    rw [emit_eq (pop w), ← slots_pop h]
termination_by (slots w).length
decreasing_by
  have nz : w ≠ 0#64 := by assumption
  rw [slots_pop nz]
  simp

def word (words : Words) (i : Nat) := words[i]?.getD 0

def marked (words : Words) (i : Nat) := (word words (i / 64)).getLsbD (i % 64)

def scan (words : Words) :=
  (List.range words.size).flatMap fun i => (emit (word words i)).map (i * 64 + ·)

theorem scan_eq (words : Words) :
    scan words = (List.range (words.size * 64)).filter (marked words) := by
  have group (n : Nat) : List.range (n * 64) =
      (List.range n).flatMap (fun i => (List.range 64).map (i * 64 + ·)) := by
    induction n with
    | zero => simp
    | succ n ih =>
      rw [Nat.succ_mul, List.range_add, ih, List.range_succ (n := n)]
      simp
  rw [group, List.filter_flatMap]
  unfold scan
  apply congrArg (List.flatMap · (List.range words.size))
  funext i
  rw [emit_eq, List.filter_map]
  apply congrArg (List.map (i * 64 + ·))
  apply List.filter_congr
  intro j hj
  have lt := List.mem_range.mp hj
  simp only [Function.comp_apply, marked, show (i * 64 + j) / 64 = i by omega,
    show (i * 64 + j) % 64 = j by omega]

theorem slots_length (w : Word) : (slots w).length = w.cpop.toNat := by
  have count (n : Nat) :
      ((List.range n).filter w.getLsbD).length = w.cpopNatRec n 0 := by
    induction n with
    | zero => rfl
    | succ n ih =>
      rw [List.range_succ, List.filter_append, List.length_append, ih,
        BitVec.cpopNatRec_succ, BitVec.cpopNatRec_eq (x := w) (n := n)
          (0 + (w.getLsbD n).toNat)]
      cases h : w.getLsbD n <;> simp [h]
  rw [slots, BitVec.toNat_cpop, count]

-- The sum used to reserve the position vector is the exact number of pushes.
theorem scan_length (words : Words) :
    (scan words).length =
      ((List.range words.size).map fun i => (word words i).cpop.toNat).sum := by
  simp only [scan, List.length_flatMap, List.length_map, emit_eq, slots_length]

def mark (words : Words) (x : Id) :=
  match index.locate x with
  | none => words
  | some i =>
    words.setIfInBounds (i / 64) (word words (i / 64) ||| one (i % 64))

theorem mark_size (words : Words) (x : Id) :
    (mark index words x).size = words.size := by
  unfold mark
  split <;> simp

theorem mark_iff (words : Words) (room : keys.size ≤ words.size * 64) (i : Nat) (x : Id) :
    marked (mark index words x) i = true ↔ marked words i = true ∨ keys[i]? = some x := by
  rw [← index.exactAt]
  cases h : index.locate x with
  | none => simp [mark, h]
  | some j =>
    have inside := in_bounds index h
    have slot : j / 64 < words.size := by omega
    by_cases same : j / 64 = i / 64
    · have eq : i % 64 = j % 64 ↔ j = i := by omega
      simp only [mark, h, marked, ← same, word, Array.getElem?_setIfInBounds_self_of_lt slot]
      simp [one_at (Nat.mod_lt i (by decide : 0 < 64)), eq]
    · have ne : j ≠ i := by omega
      simp [mark, h, marked, word, same, ne]

theorem marks_iff (words : Words) (room : keys.size ≤ words.size * 64) (i : Nat)
    (wanted : List Id) :
    marked (wanted.foldl (mark index) words) i = true ↔
      marked words i = true ∨ keys[i]?.any wanted.contains = true := by
  induction wanted generalizing words with
  | nil => cases keys[i]? <;> simp
  | cons x xs ih =>
    rw [List.foldl_cons, ih _ (by rwa [mark_size]), mark_iff index words room]
    cases keys[i]? <;> simp [or_assoc]

def fast (wanted : List Id) :=
  let empty : Words := Array.replicate ((keys.size + 63) / 64) 0
  scan (wanted.foldl (mark index) empty)

theorem fast_eq_reference (wanted : List Id) :
    fast index wanted = reference keys wanted := by
  let empty : Words := Array.replicate ((keys.size + 63) / 64) 0
  have room : keys.size ≤ empty.size * 64 := by simp [empty]; omega
  have size (xs : List Id) (ws : Words) : (xs.foldl (mark index) ws).size = ws.size := by
    induction xs generalizing ws with
    | nil => rfl
    | cons x xs ih => rw [List.foldl_cons, ih, mark_size]
  have clear (i : Nat) : marked empty i = false := by
    simp [marked, word, empty, Array.getElem?_replicate]
    split <;> simp
  change scan (wanted.foldl (mark index) empty) = _
  rw [scan_eq, size, ← Nat.add_sub_of_le room, List.range_add, List.filter_append]
  have test (i : Nat) : marked (wanted.foldl (mark index) empty) i =
      keys[i]?.any wanted.contains := by
    exact Bool.eq_iff_iff.mpr (by simp only [marks_iff index empty room, clear, Bool.false_eq_true,
      false_or])
  simp only [funext test, reference]
  have tail : ((List.range (empty.size * 64 - keys.size)).map (keys.size + ·)).filter
      (fun i => keys[i]?.any wanted.contains) = [] := by
    apply List.filter_eq_nil_iff.mpr
    intro i hi
    obtain ⟨j, _, rfl⟩ := List.mem_map.mp hi
    simp
  rw [tail, List.append_nil]

theorem compact_eq {α : Type} (copy : List Nat → α) (names heads tails : List Id) :
    copy (fast index (names ++ heads ++ tails)) =
      copy (withSet keys (names ++ heads ++ tails)) := by
  rw [fast_eq_reference, set_eq]

end Retention
