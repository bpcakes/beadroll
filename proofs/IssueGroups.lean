import Std

namespace IssueGroups

variable {Issue Event Issues Events : Type}

structure Row (Issue Event : Type) where
  issue : Issue
  writers : List Event

structure Group where
  count : Nat
  bytes : List UInt8

abbrev State (Issues Events : Type) := Issues × Events

variable (insert : Issues → Issue → Issues) (observe : Events → Event → Events)
variable (read : Nat → List UInt8 → Option (List (Row Issue Event) × List UInt8))

-- A group must hold exactly its allotted records. The shared text table
-- is fixed for the entire read and is a parameter of the record parser.
def checked (g : Group) : Option (List (Row Issue Event)) := do
  let (rows, rest) ← read g.count g.bytes
  guard (rows.length = g.count ∧ rest.isEmpty)
  return rows

def step (s : State Issues Events) (r : Row Issue Event) :=
  (insert s.1 r.issue, r.writers.foldl observe s.2)

def reference (s : State Issues Events) : List Group → Option (State Issues Events)
  | [] => some s
  | g :: gs => do
    let rows ← checked read g
    reference (rows.foldl (step insert observe) s) gs

-- Stage all writer events independently of the issue insertion loop.
def install (s : State Issues Events) (rows : List (Row Issue Event)) :=
  ((rows.map Row.issue).foldl insert s.1, (rows.flatMap Row.writers).foldl observe s.2)

theorem split_passes (s : State Issues Events) (rows : List (Row Issue Event)) :
    install insert observe s rows = rows.foldl (step insert observe) s := by
  induction rows generalizing s with
  | nil => rfl
  | cons r rs ih =>
    rw [List.foldl_cons, ← ih]
    simp [install, step, List.foldl_append]

abbrev Job (Issue Event : Type) := Sum Group (Task (Option (List (Row Issue Event))))

def submit (ran : Group → Bool) (g : Group) : Job Issue Event :=
  if ran g then .inr (Task.spawn fun _ => checked read g) else .inl g

def finish : Job Issue Event → Option (List (Row Issue Event))
  | .inl g => checked read g
  | .inr t => t.get

theorem finish_submit (ran : Group → Bool) (g : Group) :
    finish read (submit read ran g) = checked read g := by
  unfold submit
  split <;> rfl

def gather (s : State Issues Events) : List (Job Issue Event) → Option (State Issues Events)
  | [] => some s
  | j :: jobs => do
    let rows ← finish read j
    gather (install insert observe s rows) jobs

def fast (ran : Group → Bool) (s : State Issues Events) (groups : List Group) :=
  gather insert observe read s (groups.map (submit read ran))

theorem fast_eq_reference (ran : Group → Bool) (s : State Issues Events) (gs : List Group) :
    fast insert observe read ran s gs = reference insert observe read s gs := by
  unfold fast
  induction gs generalizing s with
  | nil => rfl
  | cons g gs ih =>
    simp only [List.map_cons, gather, reference, finish_submit, split_passes, ih]

-- The directory uses the quotient for each group and distributes one
-- extra row to each of the first n % 4 groups.
def edge (n i : Nat) := (n / 4) * i + min (n % 4) i

def groupCount (n i : Nat) := edge n (i + 1) - edge n i

theorem covers (n : Nat) :
    groupCount n 0 + groupCount n 1 + groupCount n 2 + groupCount n 3 = n := by
  simp [groupCount, edge]
  omega

def readAll : List Group → Option (List (Row Issue Event))
  | [] => some []
  | g :: gs => do
    let rows ← checked read g
    let rest ← readAll gs
    return rows ++ rest

-- Forget the directory after validating each group. The resulting
-- serial reference applies the original loop once over all records.
def linear (s : State Issues Events) (gs : List Group) :=
  (readAll read gs).map fun rows => rows.foldl (step insert observe) s

theorem reference_eq_linear (s : State Issues Events) (gs : List Group) :
    reference insert observe read s gs = linear insert observe read s gs := by
  induction gs generalizing s with
  | nil => rfl
  | cons g gs ih =>
    cases hg : checked read g with
    | none => simp [reference, linear, readAll, hg]
    | some rows =>
      cases hr : readAll read gs <;>
        simp [reference, readAll, hg, ih, linear, hr, List.foldl_append]

theorem fast_eq_linear (ran : Group → Bool) (s : State Issues Events) (gs : List Group) :
    fast insert observe read ran s gs = linear insert observe read s gs :=
  (fast_eq_reference _ _ _ _ _ _).trans (reference_eq_linear _ _ _ _ _)

-- The main thread takes the first slice. For four groups, use one,
-- two or four lanes according to the number of spare CPUs.
def width (spare : Nat) := (4 + spare) / (spare + 1)

theorem reserved (spare : Nat) :
    0 < width spare ∧ 4 ≤ (spare + 1) * width spare := by
  have pos : 0 < spare + 1 := by omega
  have bound := Nat.mod_lt (4 + spare) pos
  have eq := Nat.mod_add_div (4 + spare) (spare + 1)
  unfold width
  constructor
  · exact (Nat.div_pos (by omega) pos)
  · omega

variable {Keys : Type}
variable (decode : List UInt8 → Option (Keys × Nat))

-- The key reader reports the number of bytes consumed. Retain the exact
-- suffix for the remaining state fields even when the keys finish early.
def restoreKeys (bytes : List UInt8) (result : Option (Keys × Nat)) :
    Option (Keys × List UInt8) := do
  let (keys, used) ← result
  guard (used ≤ bytes.length)
  return (keys, bytes.drop used)

def sequential (s : State Issues Events) (gs : List Group) (tail : List UInt8) := do
  let records ← linear insert observe read s gs
  let keys ← restoreKeys tail (decode tail)
  return (records, keys)

def launch (started : Bool) (tail : List UInt8) :=
  if started then some (Task.spawn fun _ => decode tail) else none

def joinKeys (tail : List UInt8) (job : Option (Task (Option (Keys × Nat)))) :=
  match job with
  | none => decode tail
  | some t => t.get

theorem join_launch (started : Bool) (tail : List UInt8) :
    joinKeys decode tail (launch decode started tail) = decode tail := by
  cases started <;> rfl

def overlap (ran : Group → Bool) (started : Bool) (s : State Issues Events)
    (gs : List Group) (tail : List UInt8) := do
  let job := launch decode started tail
  let records ← fast insert observe read ran s gs
  let keys ← restoreKeys tail (joinKeys decode tail job)
  return (records, keys)

theorem overlap_eq_sequential (ran : Group → Bool) (started : Bool)
    (s : State Issues Events) (gs : List Group) (tail : List UInt8) :
    overlap insert observe read decode ran started s gs tail =
      sequential insert observe read decode s gs tail := by
  simp only [overlap, sequential, join_launch, fast_eq_linear]

theorem keys_fit (spare : Nat) :
    4 ≤ (spare + 1 - (if spare ≥ 4 then 1 else 0)) * width spare := by
  split
  · have positive := (reserved spare).1
    have le := Nat.mul_le_mul_right (width spare) (show 4 ≤ spare + 1 - 1 by omega)
    omega
  · simpa using (reserved spare).2

def budget (n spare : Nat) :=
  if n < 1024 then 0 else if n < 4096 then min spare 1 else spare

theorem budget_le (n spare : Nat) : budget n spare ≤ spare := by
  unfold budget
  split
  · omega
  · split <;> omega

theorem serial (n spare : Nat) (few : n < 1024 ∨ spare = 0) : budget n spare = 0 := by
  unfold budget
  split
  · rfl
  · split <;> omega

theorem two_lanes (n spare : Nat) (active : 0 < spare) (lo : 1024 ≤ n)
    (hi : n < 4096) : width (budget n spare) = 2 := by
  have one : min spare 1 = 1 := by omega
  simp [width, budget, Nat.not_lt_of_le lo, hi, one]

theorem two_lanes_eq_linear (ran : Group → Bool) (s : State Issues Events) (gs : List Group) :
    fast insert observe read ran s (gs.take 2 ++ gs.drop 2) =
      linear insert observe read s gs := by
  rw [List.take_append_drop, fast_eq_linear]

end IssueGroups
