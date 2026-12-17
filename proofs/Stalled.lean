import Std

namespace Stalled

abbrev Rows := Array (List Nat)

-- Ordering has already counted all parents, including missing ones.
structure Graph where
  ids : Array Nat
  causes : Rows
  waiting : Array Int
  ready : List Nat
  quarantined : List Nat
  loose : Bool

structure State where
  ready : List Nat
  waiting : Array Int
  seen : Array Bool
  ordered : Array Nat
  loose : Bool

structure Result where
  ordered : Array Nat
  pending : List Nat
  loose : Bool
  causes : Rows
  reverse : Option Rows
  deriving BEq

def initial (g : Graph) : State :=
  ⟨g.ready, g.waiting, Array.replicate g.ids.size false, #[], g.loose⟩

def reverseRows (g : Graph) : Rows :=
  (Array.range g.ids.size).foldl (init := Array.replicate g.ids.size []) fun rows i =>
    (g.causes[i]?.getD []).foldl (fun acc p => acc.modify p (i :: ·)) rows

def enqueue (g : Graph) (ready : List Nat) (i : Nat) :=
  let key := fun j : Nat => g.ids[j]?.getD 0
  (i :: ready).mergeSort fun x y =>
    decide (key x < key y ∨ (key x = key y ∧ x ≤ y))

def release (g : Graph) (s : State) (i : Nat) : State :=
  let waiting := s.waiting.modify i (· - 1)
  let ready := if waiting[i]? == some 0 then enqueue g s.ready i else s.ready
  {s with waiting, ready}

def force (g : Graph) (s : State) (i : Nat) : State :=
  {s with ready := enqueue g s.ready i, waiting := s.waiting.modify i (fun _ => 0), loose := true}

def stuck (g : Graph) (s : State) : List Nat :=
  g.quarantined.filter fun i => s.seen[i]? == some false && (s.waiting[i]?.getD 0 > 0)

def releaseCandidates (g : Graph) (s : State) : List Nat :=
  if g.quarantined.isEmpty then [] else stuck g s

theorem release_eq (g : Graph) : releaseCandidates g = stuck g := by
  funext s
  unfold releaseCandidates
  split
  · rename_i h
    simp at h
    simp [stuck, h]
  · rfl

def drain (g : Graph) (findStuck : State → List Nat) (rows : Rows) : Nat → State → State
  | 0, s => s
  | n + 1, s =>
    match s.ready with
    | i :: rest =>
      let next := {s with
        ready := rest
        ordered := s.ordered.push i
        seen := s.seen.modify i (fun _ => true)}
      drain g findStuck rows n ((rows[i]?.getD []).foldl (release g) next)
    | [] =>
      match findStuck s with
      | [] => s
      | i :: rest => drain g findStuck rows n ((i :: rest).foldl (force g) s)

theorem fold_seen (step : State → Nat → State) (keep : ∀ s i, (step s i).seen = s.seen)
    (xs : List Nat) (s : State) : (xs.foldl step s).seen = s.seen := by
  induction xs generalizing s with
  | nil => rfl
  | cons i xs ih => rw [List.foldl_cons, ih, keep]

theorem drain_size (g : Graph) (findStuck : State → List Nat) (rows : Rows)
    (fuel : Nat) (s : State) : (drain g findStuck rows fuel s).seen.size = s.seen.size := by
  induction fuel generalizing s with
  | zero => rfl
  | succ n ih =>
    rw [drain]
    cases h : s.ready with
    | cons i rest =>
      dsimp only
      rw [ih, fold_seen (release g) (by intros; rfl)]
      simp
    | nil =>
      dsimp only
      cases h' : findStuck s with
      | nil => rfl
      | cons i rest =>
        dsimp only
        rw [ih, fold_seen (force g) (by intros; rfl)]

def pending (g : Graph) (s : State) : List Nat :=
  (List.range g.ids.size).filter fun i => s.seen[i]? != some true

def byFlags (s : State) : List Nat :=
  (s.seen.toList.zipIdx.filter fun p => !p.1).map Prod.snd

theorem byFlags_eq (g : Graph) (s : State) (size : s.seen.size = g.ids.size) :
    byFlags s = pending g s := by
  have indices : s.seen.toList.zipIdx.map Prod.snd = List.range g.ids.size := by
    rw [List.zipIdx_map_snd, Array.length_toList, size, List.range_eq_range']
  unfold byFlags pending
  rw [← indices, List.filter_map]
  apply congrArg (List.map Prod.snd)
  apply List.filter_congr
  rintro ⟨v,i⟩ hi
  have flag : s.seen[i]? = some v := by
    simpa using List.mem_zipIdx_iff_getElem?.mp hi
  cases v <;> simp [flag]

def collectPending (s : State) : List Nat :=
  if s.seen.contains false then byFlags s else []

theorem collect_eq (g : Graph) (s : State) (size : s.seen.size = g.ids.size) :
    collectPending s = pending g s := by
  rw [← byFlags_eq g s size]
  unfold collectPending
  split
  · rfl
  · rename_i h
    have nil : (s.seen.toList.zipIdx.filter fun p => !p.1) = [] := by
      apply List.filter_eq_nil_iff.mpr
      rintro ⟨v,i⟩ hi
      have hv : v ∈ s.seen.toList := List.mem_of_getElem? (List.mem_zipIdx_iff_getElem?.mp hi)
      cases v <;> simp_all
    simp [byFlags, nil]

-- Only a shared frontier can observe the reverse rows after ordering.
def finish (g : Graph) (rows : Rows) (s : State) (left : List Nat) : Result :=
  let used := if left.isEmpty && g.quarantined.isEmpty then some rows else none
  ⟨s.ordered, left, s.loose, g.causes, used⟩

def schedule (g : Graph) (findStuck collect : State → List Nat) (fuel : Nat) : Result :=
  let rows := reverseRows g
  let final := drain g findStuck rows fuel (initial g)
  finish g rows final (collect final)

def reference (g : Graph) (fuel : Nat) : Result :=
  schedule g (stuck g) (pending g) fuel

theorem stopped (g : Graph) (ready : g.ready = []) (clean : g.quarantined = [])
    (rows : Rows) (fuel : Nat) :
    drain g (stuck g) rows fuel (initial g) = initial g := by
  cases fuel <;> simp [drain, initial, ready, stuck, clean]

theorem all_pending (g : Graph) : pending g (initial g) = List.range g.ids.size := by
  apply List.filter_eq_self.mpr
  intro i hi
  simp [initial, List.mem_range.mp hi]

def blocked (g : Graph) : Result :=
  ⟨#[], List.range g.ids.size, g.loose, g.causes, none⟩

theorem unused (g : Graph) (nonempty : g.ids.size ≠ 0) (rows : Rows) :
    finish g rows (initial g) (pending g (initial g)) = blocked g := by
  unfold finish
  rw [all_pending]
  have ne : (List.range g.ids.size).isEmpty = false := by
    cases h : g.ids.size with
    | zero => contradiction
    | succ n => simp [List.range_succ_eq_map]
  simp [ne, initial, blocked]

theorem omit_reverse (g : Graph) (ready : g.ready = []) (clean : g.quarantined = [])
    (nonempty : g.ids.size ≠ 0) (fuel : Nat) : reference g fuel = blocked g := by
  calc
    reference g fuel = finish g (reverseRows g) (initial g) (pending g (initial g)) := by
      simp [reference, schedule, stopped g ready clean]
    _ = blocked g := unused g nonempty _

def fast (g : Graph) (fuel : Nat) : Result :=
  if g.ready.isEmpty && g.ids.size != 0 && g.quarantined.isEmpty then blocked g
  else schedule g (releaseCandidates g) collectPending fuel

theorem fast_eq_reference (g : Graph) (fuel : Nat) : fast g fuel = reference g fuel := by
  unfold fast
  split
  · rename_i h
    simp at h
    exact (omit_reverse g h.1.1 h.2 (by simpa using h.1.2) fuel).symm
  · rw [release_eq]
    unfold reference schedule
    dsimp only
    rw [collect_eq g _ (by rw [drain_size]; simp [initial])]

end Stalled
