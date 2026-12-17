import Std

namespace RestoreParts

variable {StateBytes IndexBytes State Projection : Type}
variable (decode : StateBytes → Option State)
variable (attach : State → IndexBytes → Option Projection)

-- The state bytes passed to the reader have already been verified.
-- A failed read or a failed checksum yields no index.
structure Index (Bytes : Type) where
  read : Option Bytes
  verify : Bytes → Bool

def checked (index : Index IndexBytes) :=
  index.read.filter index.verify

def reference (state : StateBytes) (index : Index IndexBytes) : Option Projection := do
  let bytes ← checked index
  let parsed ← decode state
  attach parsed bytes

def combine (parsed : Option State) (verified : Option IndexBytes) : Option Projection := do
  let state ← parsed
  let bytes ← verified
  attach state bytes

theorem commute (state : StateBytes) (index : Index IndexBytes) :
    combine attach (decode state) (checked index) = reference decode attach state index := by
  cases hs : decode state <;> cases hi : checked index <;> simp [combine, reference, hs, hi]

-- If thread creation fails, the caller still owns the untouched file.
def submit (started : Bool) (index : Index IndexBytes) : Option (Task (Option IndexBytes)) :=
  if started then some (Task.spawn fun _ => checked index) else none

def receive (job : Option (Task (Option IndexBytes))) (index : Index IndexBytes) :=
  match job with
  | none => checked index
  | some task => task.get

theorem receive_submit (started : Bool) (index : Index IndexBytes) :
    receive (submit started index) index = checked index := by
  cases started <;> rfl

def overlap (started : Bool) (state : StateBytes) (index : Index IndexBytes) :=
  let job := submit started index
  let parsed := decode state
  let verified := receive job index
  combine attach parsed verified

theorem overlap_eq_reference (started : Bool) (state : StateBytes) (index : Index IndexBytes) :
    overlap decode attach started state index = reference decode attach state index :=
  calc
    _ = combine attach (decode state) (checked index) := by
      simp only [overlap, receive_submit]
    _ = _ := commute decode attach state index

def eligible (spare size length threshold : Nat) :=
  decide (2 ≤ spare ∧ threshold ≤ size ∧ threshold ≤ length)

theorem fits (available size length threshold : Nat)
    (h : eligible (available - 1) size length threshold = true) :
    3 ≤ available := by
  simp [eligible] at h
  omega

def fast (spare size length threshold : Nat) (started : Bool)
    (state : StateBytes) (index : Index IndexBytes) :=
  if eligible spare size length threshold then overlap decode attach started state index
  else reference decode attach state index

theorem fast_eq_reference (spare size length threshold : Nat) (started : Bool)
    (state : StateBytes) (index : Index IndexBytes) :
    fast decode attach spare size length threshold started state index =
      reference decode attach state index := by
  unfold fast
  split
  · exact overlap_eq_reference _ _ _ _ _
  · rfl

end RestoreParts
